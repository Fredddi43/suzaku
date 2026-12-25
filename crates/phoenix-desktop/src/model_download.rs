//! Resumable, verified model downloads from Hugging Face (used by the Autotagger panel).
//!
//! A download resolves the repository's current commit and file list through the Hub API, keeps the files that match
//! the model's patterns and fetches each one into `<name>.part` with a `Range` request (so a restart continues where it
//! stopped). A file only gets its real name after its size and, for LFS files, its **sha256** (the LFS object id the Hub
//! reports) match. Two layouts are written:
//!
//! - [`Dest::HfCache`]: the Hugging Face cache layout (`models--Org--Name/snapshots/<commit>/…` plus `refs/main`) the
//!   tagger reads with `HF_HUB_OFFLINE=1`; the snapshot holds real files, not symlinks (no symlink privilege needed).
//! - [`Dest::Dir`]: the repository's files in one folder (PixAI lives in `home/models/pixai`).
//!
//! All of it runs on a worker thread ([`start`]); the UI only reads [`Progress`] snapshots. Each file goes through
//! the shared resumable downloader in `phoenix_ai::downloader` (also used by the AI Models page), which checks the
//! server's `Content-Range`, restarts on a `200` or `416`, follows redirects only to https and stalls out after a
//! minute; this module adds the Hub listing, the cache layout and the progress accounting.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use phoenix_ai::downloader::{self, DownloadControl, DownloadError, DownloadOutcome, Transfer};
use phoenix_core::PhoenixError;
use serde_json::Value;

pub const HF_BASE: &str = "https://huggingface.co";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Resolving,
    Downloading,
    Paused,
    Done,
    Failed,
    Cancelled,
}

/// What the worker has done so far.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub phase: Phase,
    pub file: String,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// Bytes per second (smoothed).
    pub rate: f64,
    pub revision: String,
    pub error: Option<String>,
}

impl Progress {
    pub fn demo(file: &str, done: u64, total: u64, rate: f64) -> Self {
        Self {
            phase: Phase::Downloading,
            file: file.to_string(),
            files_done: 0,
            files_total: 1,
            bytes_done: done,
            bytes_total: total,
            rate,
            revision: String::new(),
            error: None,
        }
    }

    fn new() -> Self {
        Self {
            phase: Phase::Resolving,
            file: String::new(),
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            rate: 0.0,
            revision: String::new(),
            error: None,
        }
    }

    pub fn active(&self) -> bool {
        matches!(self.phase, Phase::Resolving | Phase::Downloading)
    }

    pub fn fraction(&self) -> Option<f32> {
        (self.bytes_total > 0)
            .then(|| (self.bytes_done as f32 / self.bytes_total as f32).clamp(0.0, 1.0))
    }

    pub fn eta_secs(&self) -> Option<u64> {
        (self.rate > 1.0 && self.bytes_total > self.bytes_done)
            .then(|| ((self.bytes_total - self.bytes_done) as f64 / self.rate) as u64)
    }
}

/// Where the files go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dest {
    /// `<hf_home>/models--Org--Name/snapshots/<commit>/…` and `refs/main`.
    HfCache(PathBuf),
    /// `<dir>/<file path>`.
    Dir(PathBuf),
}

/// One repository to fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub repo: String,
    /// File names or patterns with `*` (`model.safetensors`, `*.json`).
    pub patterns: Vec<String>,
    pub dest: Dest,
    /// Bearer token for gated repositories.
    pub token: Option<String>,
    /// API / download host; [`HF_BASE`] outside tests.
    pub base: String,
}

/// A running download: read [`Download::progress`], call [`Download::pause`] or [`Download::discard`].
#[derive(Clone)]
pub struct Download {
    shared: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    discard: Arc<AtomicBool>,
    control: Arc<DownloadControl>,
}

impl Download {
    pub fn progress(&self) -> Progress {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Whether the worker is currently hashing a finished file.
    pub fn is_verifying(&self) -> bool {
        self.control.is_verifying()
    }

    /// Pauses the transfer and keeps `.part` files on disk so the next start resumes it.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        self.control.pause();
    }

    /// Cancels the transfer and deletes all `.part` files for this request.
    pub fn discard(&self) {
        self.discard.store(true, Ordering::SeqCst);
        self.cancel.store(true, Ordering::SeqCst);
        self.control.cancel();
    }

    /// Stops the download and keeps the current `.part` file, so the next start resumes it.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        // Pause, not cancel: the shared downloader deletes the `.part` file on cancel.
        self.control.pause();
    }
}

impl Download {
    /// A handle that reports `progress` and runs nothing (headless snapshot scenes).
    pub fn demo(progress: Progress) -> Self {
        Self {
            shared: Arc::new(Mutex::new(progress)),
            cancel: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            discard: Arc::new(AtomicBool::new(false)),
            control: Arc::new(DownloadControl::new()),
        }
    }
}

/// Starts the download on its own thread. `wake` is called (throttled) as it advances and when it ends.
pub fn start(req: Request, wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Download {
    let shared = Arc::new(Mutex::new(Progress::new()));
    let cancel = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    let discard = Arc::new(AtomicBool::new(false));
    let control = Arc::new(DownloadControl::new());
    let d = Download {
        shared: shared.clone(),
        cancel: cancel.clone(),
        paused: paused.clone(),
        discard: discard.clone(),
        control: control.clone(),
    };
    let spawned = std::thread::Builder::new()
        .name("suzaku-model-download".into())
        .spawn({
            let shared = shared.clone();
            move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run(&req, &shared, &cancel, &control, wake.as_deref())
                }))
                .unwrap_or_else(|_| {
                    Err(Failure::Error("The download stopped unexpectedly".into()))
                });
                if discard.load(Ordering::SeqCst) {
                    remove_partials(&req.dest, &req.repo);
                }
                let mut p = shared.lock().unwrap_or_else(|e| e.into_inner());
                match result {
                    Ok(()) => p.phase = Phase::Done,
                    Err(Failure::Cancelled) => {
                        p.phase =
                            if paused.load(Ordering::SeqCst) && !discard.load(Ordering::SeqCst) {
                                Phase::Paused
                            } else {
                                Phase::Cancelled
                            };
                    }
                    Err(Failure::Error(e)) => {
                        p.phase = Phase::Failed;
                        p.error = Some(e);
                    }
                }
                drop(p);
                if let Some(w) = wake.as_deref() {
                    w();
                }
            }
        });
    if let Err(e) = spawned {
        let mut p = shared.lock().unwrap_or_else(|e| e.into_inner());
        p.phase = Phase::Failed;
        p.error = Some(format!("Could not start the download: {e}"));
    }
    d
}

enum Failure {
    Cancelled,
    Error(String),
}

impl From<String> for Failure {
    fn from(e: String) -> Self {
        Failure::Error(e)
    }
}

/// A file of the repository as the Hub lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
    /// sha256 (the LFS object id); `None` for small files stored in git (checked by size only).
    pub sha256: Option<String>,
}

/// `*` matches any run of characters; everything else is literal.
pub fn pattern_matches(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            let Some(r) = rest.strip_prefix(part) else {
                return false;
            };
            rest = r;
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            let Some(at) = rest.find(part) else {
                return false;
            };
            rest = &rest[at + part.len()..];
        }
    }
    true
}

/// A relative path with no `..`, root or drive parts (the Hub's file list is data from the network).
pub fn safe_relative(path: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    let ok = !path.is_empty()
        && !path.contains('\\')
        && p.components().all(|c| matches!(c, Component::Normal(_)));
    ok.then(|| p.to_path_buf())
}

/// `models--Org--Name` for `Org/Name`.
pub fn cache_dir_name(repo: &str) -> String {
    format!("models--{}", repo.replace('/', "--"))
}

fn http_error(status: reqwest::StatusCode, what: &str, has_token: bool) -> String {
    match status.as_u16() {
        401 | 403 => {
            if has_token {
                format!(
                    "{what}: access denied (HTTP {}). Your Hugging Face token has no access to this model: accept its terms on the model page first.",
                    status.as_u16()
                )
            } else {
                format!(
                    "{what}: this model is gated (HTTP {}). Accept its terms on huggingface.co and give Suzaku a Hugging Face token (HF_TOKEN).",
                    status.as_u16()
                )
            }
        }
        404 => format!("{what}: not found on Hugging Face (HTTP 404)"),
        s => format!("{what}: HTTP {s}"),
    }
}

async fn get_json(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Result<Value, String> {
    let mut rq = client.get(url);
    if let Some(t) = token {
        rq = rq.bearer_auth(t);
    }
    let resp = rq.send().await.map_err(|e| network_error(&e))?;
    if !resp.status().is_success() {
        return Err(http_error(resp.status(), "Hugging Face", token.is_some()));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| format!("Hugging Face sent an unreadable answer: {e}"))
}

fn network_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "The connection to Hugging Face timed out".to_string()
    } else if e.is_connect() {
        "Cannot reach Hugging Face (check the internet connection)".to_string()
    } else {
        format!("Network error: {e}")
    }
}

/// The repository's current commit and its files that match `patterns`.
pub async fn resolve(
    client: &reqwest::Client,
    base: &str,
    repo: &str,
    patterns: &[String],
    token: Option<&str>,
) -> Result<(String, Vec<RemoteFile>), String> {
    let info = get_json(client, &format!("{base}/api/models/{repo}"), token).await?;
    let revision = info
        .get("sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or("Hugging Face did not report a commit for this model")?
        .to_string();
    let tree = get_json(
        client,
        &format!("{base}/api/models/{repo}/tree/{revision}?recursive=true"),
        token,
    )
    .await?;
    let mut files = Vec::new();
    for entry in tree
        .as_array()
        .ok_or("Hugging Face sent an unexpected file list")?
    {
        if entry.get("type").and_then(Value::as_str) != Some("file") {
            continue;
        }
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        if !patterns.iter().any(|p| pattern_matches(p, path)) {
            continue;
        }
        if safe_relative(path).is_none() {
            return Err(format!("Refusing a file with an unsafe path: {path}"));
        }
        let lfs = entry.get("lfs");
        let size = lfs
            .and_then(|l| l.get("size"))
            .or_else(|| entry.get("size"))
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("No size for {path}"))?;
        let sha256 = lfs
            .and_then(|l| l.get("oid"))
            .and_then(Value::as_str)
            .map(|s| s.trim_start_matches("sha256:").to_ascii_lowercase());
        if let Some(h) = &sha256
            && (h.len() != 64 || !h.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(format!(
                "Hugging Face reported a malformed checksum for {path}"
            ));
        }
        files.push(RemoteFile {
            path: path.to_string(),
            size,
            sha256,
        });
    }
    if files.is_empty() {
        return Err("No matching files in this repository".to_string());
    }
    Ok((revision, files))
}

fn run(
    req: &Request,
    shared: &Arc<Mutex<Progress>>,
    cancel: &Arc<AtomicBool>,
    control: &DownloadControl,
    wake: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<(), Failure> {
    let token = req.token.as_deref().filter(|t| !t.is_empty());
    let (revision, files) = {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Failure::Error(format!("Cannot start networking: {e}")))?;
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(20))
                .user_agent("suzaku-model-download")
                .build()
                .map_err(|e| Failure::Error(e.to_string()))?;
            resolve(&client, &req.base, &req.repo, &req.patterns, token)
                .await
                .map_err(Failure::Error)
        })?
    };
    let root = match &req.dest {
        Dest::HfCache(home) => home
            .join(cache_dir_name(&req.repo))
            .join("snapshots")
            .join(&revision),
        Dest::Dir(dir) => dir.clone(),
    };
    let skip: Vec<bool> = files
        .iter()
        .map(|f| {
            root.join(safe_relative(&f.path).unwrap_or_default())
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() == f.size)
        })
        .collect();
    let existing_parts: Vec<u64> = files
        .iter()
        .zip(&skip)
        .map(|(f, skipped)| {
            if *skipped {
                return 0;
            }
            let Some(rel) = safe_relative(&f.path) else {
                return 0;
            };
            let part = downloader::part_path(&root.join(rel));
            match std::fs::metadata(&part) {
                Ok(m) if m.is_file() && m.len() <= f.size => m.len(),
                _ => 0,
            }
        })
        .collect();
    {
        let mut p = shared.lock().unwrap_or_else(|e| e.into_inner());
        p.phase = Phase::Downloading;
        p.revision = revision.clone();
        p.files_total = files.len();
        p.bytes_total = files.iter().map(|f| f.size).sum();
        let skipped_bytes: u64 = files
            .iter()
            .zip(&skip)
            .filter(|(_, s)| **s)
            .map(|(f, _)| f.size)
            .sum();
        p.bytes_done = skipped_bytes + existing_parts.iter().sum::<u64>();
        p.files_done = skip.iter().filter(|s| **s).count();
    }
    let meter = Mutex::new(Meter::new(shared, wake));
    for ((file, skipped), initial_part) in files.iter().zip(&skip).zip(&existing_parts) {
        if *skipped {
            continue;
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(Failure::Cancelled);
        }
        let rel = safe_relative(&file.path).ok_or_else(|| Failure::Error("unsafe path".into()))?;
        let dest = root.join(&rel);
        {
            let mut p = shared.lock().unwrap_or_else(|e| e.into_inner());
            p.file = file.path.clone();
        }
        let url = format!(
            "{}/{}/resolve/{}/{}",
            req.base, req.repo, revision, file.path
        );
        fetch(&url, &dest, file, token, *initial_part, control, &meter)?;
        let mut p = shared.lock().unwrap_or_else(|e| e.into_inner());
        p.files_done += 1;
    }
    if let Dest::HfCache(home) = &req.dest {
        let refs = home.join(cache_dir_name(&req.repo)).join("refs");
        std::fs::create_dir_all(&refs)
            .map_err(|e| Failure::Error(format!("Cannot write {}: {e}", refs.display())))?;
        std::fs::write(refs.join("main"), &revision)
            .map_err(|e| Failure::Error(format!("Cannot write the cache ref: {e}")))?;
    }
    Ok(())
}

/// Progress accounting shared by the files of one download: bytes, a smoothed rate, throttled wakes.
struct Meter<'a> {
    shared: &'a Arc<Mutex<Progress>>,
    wake: Option<&'a (dyn Fn() + Send + Sync)>,
    last: Instant,
    last_bytes: u64,
    last_wake: Instant,
}

impl<'a> Meter<'a> {
    fn new(shared: &'a Arc<Mutex<Progress>>, wake: Option<&'a (dyn Fn() + Send + Sync)>) -> Self {
        Self {
            shared,
            wake,
            last: Instant::now(),
            last_bytes: 0,
            last_wake: Instant::now() - Duration::from_secs(1),
        }
    }

    fn add(&mut self, bytes: u64) {
        let mut p = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        p.bytes_done += bytes;
        self.last_bytes += bytes;
        let el = self.last.elapsed().as_secs_f64();
        if el >= 0.5 {
            let inst = self.last_bytes as f64 / el;
            p.rate = if p.rate > 0.0 {
                p.rate * 0.7 + inst * 0.3
            } else {
                inst
            };
            self.last = Instant::now();
            self.last_bytes = 0;
        }
        drop(p);
        if self.last_wake.elapsed() >= Duration::from_millis(250) {
            self.last_wake = Instant::now();
            if let Some(w) = self.wake {
                w();
            }
        }
    }

    fn rewind(&mut self, bytes: u64) {
        let mut p = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        p.bytes_done = p.bytes_done.saturating_sub(bytes);
    }
}

/// Downloads one file to `dest` through `<dest>.part` with the shared downloader, resuming a partial file, and only
/// renames it once its size and (for LFS files) sha256 match. A wrong checksum deletes the partial file (a retry starts
/// clean); a broken or stalled connection keeps it for the next run.
fn fetch(
    url: &str,
    dest: &Path,
    file: &RemoteFile,
    token: Option<&str>,
    initial_part: u64,
    control: &DownloadControl,
    meter: &Mutex<Meter<'_>>,
) -> Result<(), Failure> {
    // Seed with bytes already on disk so resuming a `.part` file does not spike the transfer rate.
    let reported = Mutex::new(initial_part);
    let on_progress = |bytes: u64| {
        let mut last = reported.lock().unwrap_or_else(|e| e.into_inner());
        let mut meter = meter.lock().unwrap_or_else(|e| e.into_inner());
        if bytes >= *last {
            meter.add(bytes - *last);
        } else {
            // The server restarted the file: those bytes no longer count.
            meter.rewind(*last - bytes);
        }
        *last = bytes;
    };
    let transfer = Transfer {
        url,
        dest,
        expected_size: file.size,
        sha256: file.sha256.as_deref(),
        bearer_token: token,
        mark_verified: false,
        on_progress: Some(&on_progress),
    };
    match downloader::download(&transfer, control) {
        Ok(DownloadOutcome::Completed(_)) => Ok(()),
        Ok(DownloadOutcome::Cancelled | DownloadOutcome::Paused) => Err(Failure::Cancelled),
        Err(DownloadError::Status(status)) => Err(Failure::Error(http_error(
            reqwest::StatusCode::from_u16(status).unwrap_or(reqwest::StatusCode::BAD_GATEWAY),
            &file.path,
            token.is_some(),
        ))),
        Err(DownloadError::Interrupted(what)) => Err(Failure::Error(format!(
            "{}: {what}; the partial file is kept, try again",
            file.path
        ))),
        Err(DownloadError::Other(PhoenixError::Protocol(what))) => {
            Err(Failure::Error(format!("{}: {what}", file.path)))
        }
        // A local disk problem: name the local file, not the repository path.
        Err(DownloadError::Other(PhoenixError::Io(e))) => {
            Err(Failure::Error(format!("{}: {e}", dest.display())))
        }
        Err(DownloadError::Other(e)) => Err(Failure::Error(format!("{}: {e}", file.path))),
    }
}

/// Installed copies of a repository in an HF cache: the newest snapshot that holds every one of `required` files.
pub fn find_in_cache(hf_home: &Path, repo: &str, required: &[&str]) -> Option<(PathBuf, u64)> {
    let snaps = hf_home.join(cache_dir_name(repo)).join("snapshots");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for e in std::fs::read_dir(snaps).ok()?.flatten() {
        let dir = e.path();
        if required.iter().all(|r| dir.join(r).is_file()) {
            let t = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                best = Some((t, dir));
            }
        }
    }
    let (_, dir) = best?;
    let size = dir_size(&dir);
    Some((dir, size))
}

fn part_scan_root(dest: &Dest, repo: &str) -> PathBuf {
    match dest {
        Dest::HfCache(home) => home.join(cache_dir_name(repo)).join("snapshots"),
        Dest::Dir(dir) => dir.clone(),
    }
}

/// Total size of `.part` files present on disk for `(dest, repo)`.
pub fn partial_bytes(dest: &Dest, repo: &str) -> u64 {
    let mut total = 0;
    let mut stack = vec![part_scan_root(dest, repo)];
    while let Some(d) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in read.flatten() {
            let path = e.path();
            match std::fs::metadata(&path) {
                Ok(m) if m.is_dir() => stack.push(path),
                Ok(m) if path.extension().is_some_and(|ext| ext == "part") => total += m.len(),
                _ => {}
            }
        }
    }
    total
}

/// Removes `.part` files below `(dest, repo)`.
pub fn remove_partials(dest: &Dest, repo: &str) {
    let root = part_scan_root(dest, repo);
    let mut dirs = Vec::new();
    let mut stack = vec![root];
    while let Some(d) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&d) else {
            continue;
        };
        dirs.push(d);
        for e in read.flatten() {
            let path = e.path();
            match std::fs::metadata(&path) {
                Ok(m) if m.is_dir() => stack.push(path),
                Ok(_) if path.extension().is_some_and(|ext| ext == "part") => {
                    let _ = std::fs::remove_file(&path);
                }
                _ => {}
            }
        }
    }
    for d in dirs.into_iter().rev() {
        let _ = std::fs::remove_dir(&d);
    }
}

/// Total size of the files below `dir` (symlinks count by their target).
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in read.flatten() {
            match std::fs::metadata(e.path()) {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => total += m.len(),
                Err(_) => {}
            }
        }
    }
    total
}

pub fn format_bytes(b: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Behaviour {
        /// Close the connection after this many body bytes on the first file request.
        cut_first_body_at: Option<usize>,
        ignore_range: bool,
        /// Status for every file request (401/403 for a gated repo).
        file_status: Option<u16>,
        /// Corrupt the served bytes.
        corrupt: bool,
        /// Extra entry with a dangerous path in the tree.
        evil_path: bool,
        /// Send this many body bytes on the first file request, then stall with the connection open.
        hold_first_body_at: Option<usize>,
    }

    struct Server {
        base: String,
        ranges: Arc<Mutex<Vec<Option<String>>>>,
        hits: Arc<AtomicUsize>,
    }

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";

    fn payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn serve(files: Vec<(&'static str, Vec<u8>, bool)>, b: Behaviour) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let (r2, h2) = (ranges.clone(), hits.clone());
        let b = Arc::new(b);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (files, b, r2, h2) = (files.clone(), b.clone(), r2.clone(), h2.clone());
                std::thread::spawn(move || handle(stream, &files, &b, &r2, &h2));
            }
        });
        Server { base, ranges, hits }
    }

    fn handle(
        mut stream: TcpStream,
        files: &[(&'static str, Vec<u8>, bool)],
        b: &Behaviour,
        ranges: &Mutex<Vec<Option<String>>>,
        hits: &AtomicUsize,
    ) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
        let mut range = None;
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap_or(0) <= 2 {
                break;
            }
            if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                range = Some(v.trim().trim_end_matches('-').to_string());
            }
        }
        let send = |s: &mut TcpStream, status: &str, body: &[u8], extra: &str| {
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(body);
        };
        if path == "/api/models/org/model" {
            return send(
                &mut stream,
                "200 OK",
                format!(r#"{{"sha":"{REV}"}}"#).as_bytes(),
                "",
            );
        }
        if path.starts_with(&format!("/api/models/org/model/tree/{REV}")) {
            let mut entries: Vec<String> = files
                .iter()
                .map(|(name, data, lfs)| {
                    // The listed checksum is always of the original bytes; `corrupt` damages what is served.
                    let sha = downloader::sha256_bytes(data);
                    if *lfs {
                        format!(r#"{{"type":"file","path":"{name}","size":{},"lfs":{{"oid":"{sha}","size":{}}}}}"#, data.len(), data.len())
                    } else {
                        format!(r#"{{"type":"file","path":"{name}","size":{}}}"#, data.len())
                    }
                })
                .collect();
            entries.push(r#"{"type":"directory","path":"sub"}"#.into());
            if b.evil_path {
                entries.push(r#"{"type":"file","path":"../evil.bin","size":1}"#.into());
            }
            return send(
                &mut stream,
                "200 OK",
                format!("[{}]", entries.join(",")).as_bytes(),
                "",
            );
        }
        if let Some(rest) = path.strip_prefix(&format!("/org/model/resolve/{REV}/")) {
            let n = hits.fetch_add(1, Ordering::SeqCst);
            ranges.lock().unwrap().push(range.clone());
            if let Some(code) = b.file_status {
                return send(&mut stream, &format!("{code} X"), b"denied", "");
            }
            let Some((_, data, _)) = files.iter().find(|(name, ..)| *name == rest) else {
                return send(&mut stream, "404 Not Found", b"", "");
            };
            let mut data = data.clone();
            if b.corrupt && !data.is_empty() {
                data[0] ^= 0xff;
            }
            let start = if b.ignore_range {
                0
            } else {
                range
                    .as_deref()
                    .and_then(|r| r.parse::<usize>().ok())
                    .unwrap_or(0)
            };
            let body = &data[start.min(data.len())..];
            let (status, extra) = if start > 0 {
                (
                    "206 Partial Content",
                    format!(
                        "Content-Range: bytes {start}-{}/{}\r\n",
                        data.len() - 1,
                        data.len()
                    ),
                )
            } else {
                ("200 OK", String::new())
            };
            if n == 0
                && let Some(cut) = b.cut_first_body_at
            {
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body[..cut.min(body.len())]);
                return; // connection dropped mid-body
            }
            if n == 0
                && let Some(hold) = b.hold_first_body_at
            {
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body[..hold.min(body.len())]);
                let _ = stream.flush();
                std::thread::sleep(Duration::from_secs(60));
                return;
            }
            return send(&mut stream, status, body, &extra);
        }
        send(&mut stream, "404 Not Found", b"", "");
    }

    fn request(s: &Server, dest: Dest, patterns: &[&str]) -> Request {
        Request {
            repo: "org/model".into(),
            patterns: patterns.iter().map(|p| p.to_string()).collect(),
            dest,
            token: None,
            base: s.base.clone(),
        }
    }

    fn finish(d: &Download) -> Progress {
        let t = Instant::now();
        loop {
            let p = d.progress();
            if !p.active() {
                return p;
            }
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "download did not finish: {p:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn patterns() {
        assert!(pattern_matches("model.safetensors", "model.safetensors"));
        assert!(!pattern_matches(
            "model.safetensors",
            "sub/model.safetensors"
        ));
        assert!(pattern_matches("*.json", "config.json"));
        assert!(pattern_matches("*.json", "a/b.json"));
        assert!(!pattern_matches("*.json", "config.jsonl"));
        assert!(pattern_matches("a*c*e", "abcde"));
        assert!(!pattern_matches("a*c*e", "abde"));
    }

    #[test]
    fn unsafe_paths_are_refused() {
        assert!(safe_relative("a/b.json").is_some());
        for bad in ["../x", "/abs", "a/../../x", "", "a\\b", "C:/x"] {
            // `C:/x` is a normal component on Unix; the Windows build rejects it as a prefix. Everything else is rejected everywhere.
            if bad == "C:/x" && cfg!(unix) {
                continue;
            }
            assert!(safe_relative(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn downloads_into_the_hf_cache_layout_and_verifies() {
        let data = payload(300_000);
        let small = b"{\"a\":1}".to_vec();
        let s = serve(
            vec![
                ("model.safetensors", data.clone(), true),
                ("config.json", small.clone(), false),
                ("other.bin", payload(10), true),
            ],
            Behaviour::default(),
        );
        let dir = tempfile::tempdir().unwrap();
        let d = start(
            request(
                &s,
                Dest::HfCache(dir.path().to_path_buf()),
                &["model.safetensors", "config.json"],
            ),
            None,
        );
        let p = finish(&d);
        assert_eq!(p.phase, Phase::Done, "{p:?}");
        assert_eq!((p.files_done, p.files_total), (2, 2));
        assert_eq!(p.bytes_done, p.bytes_total);
        let snap = dir.path().join("models--org--model/snapshots").join(REV);
        assert_eq!(std::fs::read(snap.join("model.safetensors")).unwrap(), data);
        assert_eq!(std::fs::read(snap.join("config.json")).unwrap(), small);
        assert!(
            !snap.join("other.bin").exists(),
            "only matching files are fetched"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("models--org--model/refs/main")).unwrap(),
            REV
        );
        assert!(!snap.join("model.safetensors.part").exists());
        let (found, size) = find_in_cache(
            dir.path(),
            "org/model",
            &["model.safetensors", "config.json"],
        )
        .unwrap();
        assert_eq!(found, snap);
        assert_eq!(size, (data.len() + small.len()) as u64);
        assert!(find_in_cache(dir.path(), "org/model", &["missing.bin"]).is_none());
        // A second run downloads nothing.
        let before = s.hits.load(Ordering::SeqCst);
        let p = finish(&start(
            request(
                &s,
                Dest::HfCache(dir.path().to_path_buf()),
                &["model.safetensors", "config.json"],
            ),
            None,
        ));
        assert_eq!(p.phase, Phase::Done);
        assert_eq!(
            s.hits.load(Ordering::SeqCst),
            before,
            "complete files are not fetched again"
        );
    }

    #[test]
    fn a_partial_file_resumes_with_a_range_request() {
        let data = payload(200_000);
        let s = serve(vec![("w.bin", data.clone(), true)], Behaviour::default());
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("w.bin.part"), &data[..70_000]).unwrap();
        let p = finish(&start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["w.bin"]),
            None,
        ));
        assert_eq!(p.phase, Phase::Done, "{p:?}");
        assert_eq!(std::fs::read(dir.path().join("w.bin")).unwrap(), data);
        assert_eq!(
            s.ranges.lock().unwrap().as_slice(),
            &[Some("70000".to_string())]
        );
        assert_eq!(p.bytes_done, p.bytes_total);
    }

    #[test]
    fn a_connection_cut_mid_file_keeps_the_part_and_the_next_run_finishes_it() {
        let data = payload(400_000);
        let s = serve(
            vec![("w.bin", data.clone(), true)],
            Behaviour {
                cut_first_body_at: Some(150_000),
                ..Default::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let p = finish(&start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["w.bin"]),
            None,
        ));
        assert_eq!(p.phase, Phase::Failed);
        assert!(p.error.unwrap().contains("try again"));
        let part = std::fs::metadata(dir.path().join("w.bin.part"))
            .unwrap()
            .len();
        assert!(part > 0 && part < data.len() as u64, "{part}");
        assert!(!dir.path().join("w.bin").exists());
        let p = finish(&start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["w.bin"]),
            None,
        ));
        assert_eq!(p.phase, Phase::Done, "{p:?}");
        assert_eq!(std::fs::read(dir.path().join("w.bin")).unwrap(), data);
        assert!(
            s.ranges
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.as_deref() == Some(&part.to_string())),
            "the second run resumed at {part}"
        );
    }

    #[test]
    fn a_wrong_checksum_deletes_the_file() {
        let data = payload(50_000);
        let s = serve(
            vec![("w.bin", data, true)],
            Behaviour {
                corrupt: true,
                ..Default::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let p = finish(&start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["w.bin"]),
            None,
        ));
        assert_eq!(p.phase, Phase::Failed);
        assert!(p.error.unwrap().contains("sha256"));
        assert!(!dir.path().join("w.bin").exists());
        assert!(
            !dir.path().join("w.bin.part").exists(),
            "a corrupt download is not resumed"
        );
    }

    #[test]
    fn a_server_that_ignores_range_restarts_the_file() {
        let data = payload(120_000);
        let s = serve(
            vec![("w.bin", data.clone(), true)],
            Behaviour {
                ignore_range: true,
                ..Default::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("w.bin.part"), &data[..40_000]).unwrap();
        let p = finish(&start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["w.bin"]),
            None,
        ));
        assert_eq!(p.phase, Phase::Done, "{p:?}");
        assert_eq!(std::fs::read(dir.path().join("w.bin")).unwrap(), data);
        assert_eq!(
            p.bytes_done, p.bytes_total,
            "restarting does not double count"
        );
    }

    #[test]
    fn cancel_stops_and_keeps_the_part() {
        let data = payload(1_000_000);
        let s = serve(
            vec![("w.bin", data, true)],
            Behaviour {
                hold_first_body_at: Some(300_000),
                ..Behaviour::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let d = start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["w.bin"]),
            None,
        );
        let part_path = dir.path().join("w.bin.part");
        let t = Instant::now();
        while d.progress().bytes_done < 300_000 {
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "no progress: {:?}",
                d.progress()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        d.cancel();
        let p = finish(&d);
        assert_eq!(p.phase, Phase::Cancelled, "{p:?}");
        assert!(!dir.path().join("w.bin").exists());
        let kept = std::fs::metadata(&part_path)
            .expect("the .part file is kept")
            .len();
        assert_eq!(kept, 300_000);
    }

    #[test]
    fn a_gated_model_says_what_to_do() {
        let s = serve(
            vec![("w.bin", payload(10), true)],
            Behaviour {
                file_status: Some(401),
                ..Default::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let p = finish(&start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["w.bin"]),
            None,
        ));
        assert_eq!(p.phase, Phase::Failed);
        let e = p.error.unwrap();
        assert!(e.contains("gated") && e.contains("HF_TOKEN"), "{e}");
        let mut with_token = request(&s, Dest::Dir(dir.path().to_path_buf()), &["w.bin"]);
        with_token.token = Some("hf_x".into());
        let e = finish(&start(with_token, None)).error.unwrap();
        assert!(e.contains("accept its terms"), "{e}");
    }

    #[test]
    fn a_listing_with_an_unsafe_path_is_refused_before_anything_is_written() {
        let s = serve(
            vec![("w.bin", payload(10), true)],
            Behaviour {
                evil_path: true,
                ..Default::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let p = finish(&start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["*"]),
            None,
        ));
        assert_eq!(p.phase, Phase::Failed);
        assert!(p.error.unwrap().contains("unsafe path"));
        assert_eq!(s.hits.load(Ordering::SeqCst), 0);
        assert!(!dir.path().parent().unwrap().join("evil.bin").exists());
    }

    #[test]
    fn no_matching_file_is_an_error() {
        let s = serve(vec![("w.bin", payload(10), true)], Behaviour::default());
        let dir = tempfile::tempdir().unwrap();
        let p = finish(&start(
            request(&s, Dest::Dir(dir.path().to_path_buf()), &["nothing.here"]),
            None,
        ));
        assert_eq!(p.phase, Phase::Failed);
        assert!(p.error.unwrap().contains("No matching files"));
    }

    #[test]
    fn an_unreachable_host_is_told_in_words() {
        let dir = tempfile::tempdir().unwrap();
        let req = Request {
            repo: "org/model".into(),
            patterns: vec!["*".into()],
            dest: Dest::Dir(dir.path().to_path_buf()),
            token: None,
            base: "http://127.0.0.1:1".into(),
        };
        let p = finish(&start(req, None));
        assert_eq!(p.phase, Phase::Failed);
        assert!(p.error.unwrap().contains("Cannot reach"));
    }

    #[test]
    fn sizes_are_formatted() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1_500_000), "1.5 MB");
        assert_eq!(format_bytes(17_800_000_000), "17.8 GB");
    }

    #[test]
    fn pause_preserves_partial_bytes_and_discard_deletes_them() {
        let data = payload(1_000_000);
        let s = serve(
            vec![("w.bin", data.clone(), true)],
            Behaviour {
                hold_first_body_at: Some(300_000),
                ..Behaviour::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let dest = Dest::Dir(dir.path().to_path_buf());
        let d = start(request(&s, dest.clone(), &["w.bin"]), None);
        let part_path = dir.path().join("w.bin.part");
        let t = Instant::now();
        while d.progress().bytes_done < 300_000 {
            assert!(t.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(10));
        }
        d.pause();
        let p = finish(&d);
        assert_eq!(p.phase, Phase::Paused, "{p:?}");
        assert_eq!(partial_bytes(&dest, "org/model"), 300_000);
        assert!(part_path.exists());

        // Discarding an active resumed download removes the `.part` file from disk.
        let s2 = serve(
            vec![("w.bin", data, true)],
            Behaviour {
                hold_first_body_at: Some(200_000),
                ..Behaviour::default()
            },
        );
        let d2 = start(request(&s2, dest.clone(), &["w.bin"]), None);
        let t2 = Instant::now();
        while d2.progress().bytes_done < 500_000 {
            assert!(t2.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(10));
        }
        d2.discard();
        let p2 = finish(&d2);
        assert_eq!(p2.phase, Phase::Cancelled, "{p2:?}");
        assert_eq!(partial_bytes(&dest, "org/model"), 0);
        assert!(!part_path.exists());
    }
}
