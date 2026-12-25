//! The resumable, verified HTTP file downloader shared by the local-model catalogue
//! ([`crate::local_models`]), the llama.cpp runtime installer and the desktop autotagger's
//! Hugging Face downloads.
//!
//! A download writes `<name>.part`, resumes it with an HTTP `Range` request (checking the
//! server's `Content-Range` really starts there, and starting over on a `200` or `416`), refuses
//! a body whose length disagrees with the expected size, follows redirects only to https, and
//! renames the file into place only once its size and sha256 match. A stalled transfer fails
//! after a minute and keeps its part file for the next attempt.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use phoenix_core::{PhoenixError, Result};
use sha2::{Digest, Sha256};

use crate::llm::{block_on, download_client};

/// The sidecar that says a file was checked against `sha256`.
pub fn verified_marker(file: &Path) -> PathBuf {
    let mut name = file
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".verified");
    file.with_file_name(name)
}

/// Whether `file`'s marker holds `sha256`.
pub fn is_marked_verified(file: &Path, sha256: &str) -> bool {
    fs::read_to_string(verified_marker(file)).is_ok_and(|m| m.trim().eq_ignore_ascii_case(sha256))
}

pub(crate) fn mark_verified(file: &Path, sha256: &str) -> Result<()> {
    fs::write(verified_marker(file), sha256)?;
    Ok(())
}

const RUNNING: u8 = 0;
const PAUSED: u8 = 1;
const CANCELLED: u8 = 2;

/// Shared between a download worker and the UI: pause/cancel requests in, progress out.
#[derive(Debug, Default)]
pub struct DownloadControl {
    state: AtomicU8,
    downloaded: AtomicU64,
    total: AtomicU64,
    verifying: AtomicU8,
}

impl DownloadControl {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn pause(&self) {
        self.state.store(PAUSED, Ordering::Relaxed);
    }
    pub fn cancel(&self) {
        self.state.store(CANCELLED, Ordering::Relaxed);
    }
    /// Clears a pause or cancel so the control can drive a new attempt.
    pub fn reset(&self) {
        self.state.store(RUNNING, Ordering::Relaxed);
        self.verifying.store(0, Ordering::Relaxed);
    }
    pub fn is_paused(&self) -> bool {
        self.state.load(Ordering::Relaxed) == PAUSED
    }
    pub fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Relaxed) == CANCELLED
    }
    /// Bytes of the current file on disk so far.
    pub fn downloaded(&self) -> u64 {
        self.downloaded.load(Ordering::Relaxed)
    }
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
    /// Whether the whole file is being hashed.
    pub fn is_verifying(&self) -> bool {
        self.verifying.load(Ordering::Relaxed) != 0
    }
}

/// How a download attempt ended (errors are `Err`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadOutcome {
    /// The verified file is at this path.
    Completed(PathBuf),
    /// Paused: the `.part` file is kept and the next attempt resumes it.
    Paused,
    /// Cancelled: the `.part` file was removed.
    Cancelled,
}

/// A transfer stalled for this long fails (and keeps its `.part` file to resume).
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a waiting read re-checks for a pause or cancel.
const POLL: Duration = Duration::from_millis(200);

/// The path a download of `dest` writes to until it is verified.
pub fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    dest.with_file_name(name)
}

/// What to do with an existing `.part` file of `have` bytes for a file of `total` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumePlan {
    /// Start from byte 0.
    Fresh,
    /// Continue from this byte with a `Range` request.
    ResumeAt(u64),
    /// Everything is there: verify it.
    Verify,
}

pub fn plan_resume(have: u64, total: u64) -> ResumePlan {
    match have {
        0 => ResumePlan::Fresh,
        h if h > total => ResumePlan::Fresh,
        h if h == total => ResumePlan::Verify,
        h => ResumePlan::ResumeAt(h),
    }
}

/// One file to fetch with [`download`].
#[derive(Clone, Copy)]
pub struct Transfer<'a> {
    pub url: &'a str,
    pub dest: &'a Path,
    /// The file is only renamed to `dest` when it has exactly this size.
    pub expected_size: u64,
    /// Lower-case hex sha256 the file must have. `None` checks the size only (small files the
    /// Hugging Face Hub stores in git rather than LFS have no listed hash).
    pub sha256: Option<&'a str>,
    /// Sent as `Authorization: Bearer` (gated Hugging Face repositories). reqwest drops it when a
    /// redirect leaves the host, so a CDN never sees it.
    pub bearer_token: Option<&'a str>,
    /// Keep a `.verified` sidecar after a successful hash and trust it on the next run instead of
    /// hashing a finished file again.
    pub mark_verified: bool,
    /// Called with this file's bytes on disk as they change (back to 0 when the server restarts it).
    pub on_progress: Option<&'a (dyn Fn(u64) + Sync)>,
}

impl<'a> Transfer<'a> {
    /// A pinned file: `expected_size` and `sha256` must both match, and a `.verified` sidecar is kept.
    pub fn pinned(url: &'a str, dest: &'a Path, expected_size: u64, sha256: &'a str) -> Self {
        Self {
            url,
            dest,
            expected_size,
            sha256: Some(sha256),
            bearer_token: None,
            mark_verified: true,
            on_progress: None,
        }
    }

    fn report(&self, control: &DownloadControl, bytes: u64) {
        control.downloaded.store(bytes, Ordering::Relaxed);
        if let Some(on_progress) = self.on_progress {
            on_progress(bytes);
        }
    }
}

/// Why a download failed.
#[derive(Debug)]
pub enum DownloadError {
    /// The server answered the file request with this HTTP status.
    Status(u16),
    /// The transfer broke off (connection dropped, stalled, or ended short); the `.part` file is
    /// kept and the next attempt resumes it. The text says what happened, without advice.
    Interrupted(String),
    Other(PhoenixError),
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(status) => write!(f, "the download server answered HTTP {status}"),
            Self::Interrupted(what) => write!(f, "{what}: resume to continue"),
            Self::Other(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for DownloadError {}

impl From<PhoenixError> for DownloadError {
    fn from(error: PhoenixError) -> Self {
        Self::Other(error)
    }
}

impl From<std::io::Error> for DownloadError {
    fn from(error: std::io::Error) -> Self {
        Self::Other(error.into())
    }
}

impl From<DownloadError> for PhoenixError {
    fn from(error: DownloadError) -> Self {
        match error {
            DownloadError::Status(_) | DownloadError::Interrupted(_) => {
                PhoenixError::Protocol(error.to_string())
            }
            DownloadError::Other(error) => error,
        }
    }
}

/// Downloads `url` to `dest` (resumable, verified). Blocks; run it on a worker thread.
///
/// `expected_size` and `sha256` come from the catalogue: the file is only renamed to `dest`
/// when it has exactly that size and hash.
pub fn download_file(
    url: &str,
    dest: &Path,
    expected_size: u64,
    sha256: &str,
    control: &DownloadControl,
) -> Result<DownloadOutcome> {
    Ok(download(
        &Transfer::pinned(url, dest, expected_size, sha256),
        control,
    )?)
}

/// Downloads one file (resumable, verified). Blocks; run it on a worker thread.
///
/// The bytes go to `<dest>.part`, which a later attempt resumes with a `Range` request; the
/// part file only becomes `dest` once it has the expected size and (when given) sha256. A pause
/// keeps the part file, a cancel deletes it, a wrong hash deletes it.
pub fn download(
    t: &Transfer<'_>,
    control: &DownloadControl,
) -> std::result::Result<DownloadOutcome, DownloadError> {
    let dest = t.dest;
    let expected_size = t.expected_size;
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    control.total.store(expected_size, Ordering::Relaxed);
    if fs::metadata(dest).is_ok_and(|m| m.is_file() && m.len() == expected_size) {
        let Some(sha256) = t.sha256 else {
            // Nothing to hash against: the right size is all there is to check.
            t.report(control, expected_size);
            return Ok(DownloadOutcome::Completed(dest.to_path_buf()));
        };
        t.report(control, expected_size);
        if t.mark_verified && is_marked_verified(dest, sha256) {
            return Ok(DownloadOutcome::Completed(dest.to_path_buf()));
        }
        // The right size is not proof: hash what is there before trusting it.
        control.verifying.store(1, Ordering::Relaxed);
        let digest = sha256_file(dest, Some(control));
        control.verifying.store(0, Ordering::Relaxed);
        match digest? {
            Some(d) if d.eq_ignore_ascii_case(sha256) => {
                if t.mark_verified {
                    mark_verified(dest, sha256)?;
                }
                return Ok(DownloadOutcome::Completed(dest.to_path_buf()));
            }
            Some(_) => {
                // Not the pinned file (a corrupt copy, or something else): replace it.
                let _ = fs::remove_file(dest);
                let _ = fs::remove_file(verified_marker(dest));
                t.report(control, 0);
            }
            None if control.is_cancelled() => return Ok(DownloadOutcome::Cancelled),
            None => return Ok(DownloadOutcome::Paused),
        }
    }
    let part = part_path(dest);
    let have = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let mut plan = plan_resume(have, expected_size);
    if plan == ResumePlan::Fresh {
        // An empty or over-long part file is no use to resume.
        let _ = fs::remove_file(&part);
    }
    t.report(control, if plan == ResumePlan::Fresh { 0 } else { have });

    let mut restarted = false;
    loop {
        match plan {
            ResumePlan::Verify => break,
            ResumePlan::Fresh | ResumePlan::ResumeAt(_) => {
                let from = match plan {
                    ResumePlan::ResumeAt(n) => n,
                    _ => 0,
                };
                match block_on(fetch_into(t, &part, from, control))? {
                    Fetch::Done => break,
                    Fetch::Paused => return Ok(DownloadOutcome::Paused),
                    Fetch::Cancelled => {
                        let _ = fs::remove_file(&part);
                        return Ok(DownloadOutcome::Cancelled);
                    }
                    Fetch::RestartFresh if !restarted => {
                        // The server ignored the Range request or rejected our offset.
                        restarted = true;
                        let _ = fs::remove_file(&part);
                        t.report(control, 0);
                        plan = ResumePlan::Fresh;
                    }
                    Fetch::RestartFresh => {
                        return Err(PhoenixError::Protocol(
                            "the server would not resume or restart the download".into(),
                        )
                        .into());
                    }
                }
            }
        }
    }

    let len = fs::metadata(&part)?.len();
    if len != expected_size {
        return Err(DownloadError::Interrupted(format!(
            "download ended at {len} bytes, expected {expected_size}"
        )));
    }
    if let Some(sha256) = t.sha256 {
        control.verifying.store(1, Ordering::Relaxed);
        let digest = sha256_file(&part, Some(control));
        control.verifying.store(0, Ordering::Relaxed);
        let digest = match digest? {
            Some(d) => d,
            None => {
                // Paused or cancelled while hashing.
                if control.is_cancelled() {
                    let _ = fs::remove_file(&part);
                    return Ok(DownloadOutcome::Cancelled);
                }
                return Ok(DownloadOutcome::Paused);
            }
        };
        if !digest.eq_ignore_ascii_case(sha256) {
            let _ = fs::remove_file(&part);
            t.report(control, 0);
            return Err(PhoenixError::Protocol(
                "the downloaded file failed its sha256 check and was deleted; try again".into(),
            )
            .into());
        }
    }
    fs::rename(&part, dest)?;
    if t.mark_verified
        && let Some(sha256) = t.sha256
    {
        mark_verified(dest, sha256)?;
    }
    Ok(DownloadOutcome::Completed(dest.to_path_buf()))
}

enum Fetch {
    Done,
    Paused,
    Cancelled,
    RestartFresh,
}

async fn fetch_into(
    t: &Transfer<'_>,
    part: &Path,
    from: u64,
    control: &DownloadControl,
) -> std::result::Result<Fetch, DownloadError> {
    let expected_size = t.expected_size;
    let mut request = download_client().get(t.url);
    if let Some(token) = t.bearer_token {
        request = request.bearer_auth(token);
    }
    if from > 0 {
        request = request.header("range", format!("bytes={from}-"));
    }
    let mut response = tokio::time::timeout(STALL_TIMEOUT, request.send())
        .await
        .map_err(|_| PhoenixError::Protocol("the download server did not answer".into()))?
        .map_err(|e| {
            PhoenixError::Protocol(format!(
                "could not reach the download server ({})",
                root_cause(&e)
            ))
        })?;
    let status = response.status().as_u16();
    let mut offset = match (from, status) {
        (_, 200) => 0,
        (f, 206) if f > 0 => {
            let range_start = response
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes "))
                .and_then(|v| v.split(['-', '/']).next())
                .and_then(|v| v.parse::<u64>().ok());
            if range_start != Some(f) {
                return Ok(Fetch::RestartFresh);
            }
            f
        }
        (_, 416) => return Ok(Fetch::RestartFresh),
        (_, s) => return Err(DownloadError::Status(s)),
    };
    // A 200 after a Range request is the whole file again: start over.
    let mut file = if offset == 0 {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part)?
    } else {
        let mut f = OpenOptions::new().write(true).open(part)?;
        f.seek(SeekFrom::Start(offset))?;
        f
    };
    if let Some(len) = response.content_length()
        && offset + len != expected_size
    {
        return Err(PhoenixError::Protocol(format!(
            "the server says the file is {} bytes, expected {expected_size}: the upstream file changed",
            offset + len
        ))
        .into());
    }
    t.report(control, offset);
    let mut idle = Duration::ZERO;
    loop {
        if control.is_cancelled() {
            return Ok(Fetch::Cancelled);
        }
        if control.is_paused() {
            file.flush()?;
            return Ok(Fetch::Paused);
        }
        match tokio::time::timeout(POLL, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                idle = Duration::ZERO;
                file.write_all(&chunk)?;
                offset += chunk.len() as u64;
                t.report(control, offset);
                if offset > expected_size {
                    return Err(PhoenixError::Protocol(
                        "the server sent more data than expected".into(),
                    )
                    .into());
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                file.flush()?;
                return Err(DownloadError::Interrupted(format!(
                    "the connection dropped at {offset} bytes ({})",
                    root_cause(&e)
                )));
            }
            Err(_) => {
                idle += POLL;
                if idle >= STALL_TIMEOUT {
                    file.flush()?;
                    return Err(DownloadError::Interrupted(format!(
                        "the download stalled at {offset} bytes"
                    )));
                }
            }
        }
    }
    file.flush()?;
    Ok(Fetch::Done)
}

fn root_cause(error: &reqwest::Error) -> String {
    let mut cause = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(s) = source {
        cause = s.to_string();
        source = s.source();
    }
    cause
}

/// Lower-case hex sha256 of a file. With a `control`, a pause or cancel stops the hash and
/// returns `Ok(None)`.
pub fn sha256_file(path: &Path, control: Option<&DownloadControl>) -> Result<Option<String>> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if control.is_some_and(|c| c.is_paused() || c.is_cancelled()) {
            return Ok(None);
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some(hex(&hasher.finalize())))
}

/// Lower-case hex sha256 of `bytes`.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    // ── resume logic ──

    #[test]
    fn resume_plan_covers_every_part_file_state() {
        assert_eq!(plan_resume(0, 100), ResumePlan::Fresh);
        assert_eq!(plan_resume(40, 100), ResumePlan::ResumeAt(40));
        assert_eq!(plan_resume(100, 100), ResumePlan::Verify);
        assert_eq!(
            plan_resume(101, 100),
            ResumePlan::Fresh,
            "a part file longer than the file is garbage"
        );
    }

    #[test]
    fn part_paths_sit_beside_the_destination() {
        assert_eq!(
            part_path(Path::new("/m/x/a.gguf")),
            PathBuf::from("/m/x/a.gguf.part")
        );
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("f");
        fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p, None).unwrap().unwrap(),
            sha256_bytes(b"abc")
        );
    }

    // ── a loopback server that honours Range ──

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        /// Honour Range with 206.
        Ranges,
        /// Always answer 200 with the whole body.
        IgnoreRange,
        /// Answer 416 to any Range request.
        RejectRange,
        /// Send half the body, then hold the connection until the client leaves.
        StallHalf,
    }

    struct Server {
        url: String,
        requests: Arc<std::sync::Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // Unblock accept().
            let _ = std::net::TcpStream::connect(
                self.url
                    .trim_start_matches("http://")
                    .split('/')
                    .next()
                    .unwrap(),
            );
        }
    }

    fn serve(body: Vec<u8>, mode: Mode) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (req2, stop2) = (requests.clone(), stop.clone());
        thread::spawn(move || {
            for stream in listener.incoming() {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let range = head.lines().find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(|v| v.trim_end_matches('-').trim().parse::<usize>().unwrap_or(0))
                });
                req2.lock().unwrap().push(head);
                let total = body.len();
                let (status, start) = match (mode, range) {
                    (Mode::IgnoreRange, _) => ("200 OK", 0),
                    (Mode::RejectRange, Some(_)) => {
                        let _ = stream.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        continue;
                    }
                    (_, Some(s)) => ("206 Partial Content", s),
                    (_, None) => ("200 OK", 0),
                };
                let slice = &body[start..];
                let mut header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    slice.len()
                );
                if status.starts_with("206") {
                    header.push_str(&format!(
                        "Content-Range: bytes {start}-{}/{total}\r\n",
                        total - 1
                    ));
                }
                header.push_str("\r\n");
                let _ = stream.write_all(header.as_bytes());
                if mode == Mode::StallHalf && range.is_none() {
                    let half = slice.len() / 2;
                    let _ = stream.write_all(&slice[..half]);
                    let _ = stream.flush();
                    // Hold until the client closes (a pause) or the test ends.
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
                    let mut sink = [0u8; 16];
                    let _ = stream.read(&mut sink);
                } else {
                    let _ = stream.write_all(slice);
                }
            }
        });
        Server {
            url: format!("http://{addr}/model.gguf"),
            requests,
            stop,
        }
    }

    fn payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn a_download_verifies_and_renames_into_place() {
        let body = payload(300_000);
        let server = serve(body.clone(), Mode::Ranges);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("m/a.gguf");
        let control = DownloadControl::new();
        let out = download_file(
            &server.url,
            &dest,
            body.len() as u64,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap();
        assert_eq!(out, DownloadOutcome::Completed(dest.clone()));
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!part_path(&dest).exists());
        assert_eq!(control.downloaded(), body.len() as u64);
        // A second call is a no-op: the file is already there at its size.
        assert!(matches!(
            download_file(
                &server.url,
                &dest,
                body.len() as u64,
                &sha256_bytes(&body),
                &control
            ),
            Ok(DownloadOutcome::Completed(_))
        ));
        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "no second request"
        );
    }

    #[test]
    fn a_file_of_the_right_size_is_hashed_before_it_is_trusted() {
        let body = payload(90_000);
        let server = serve(body.clone(), Mode::Ranges);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("a.gguf");
        let control = DownloadControl::new();
        // Copied in by hand and genuine: accepted after hashing, with no request and a marker.
        fs::write(&dest, &body).unwrap();
        assert!(!is_marked_verified(&dest, &sha256_bytes(&body)));
        download_file(
            &server.url,
            &dest,
            body.len() as u64,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap();
        assert!(server.requests.lock().unwrap().is_empty());
        assert!(is_marked_verified(&dest, &sha256_bytes(&body)));
        // Copied in by hand and wrong (same size, other bytes): replaced by the real download.
        let other = tmp.path().join("b.gguf");
        let mut forged = body.clone();
        forged[100] ^= 1;
        fs::write(&other, &forged).unwrap();
        download_file(
            &server.url,
            &other,
            body.len() as u64,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap();
        assert_eq!(
            fs::read(&other).unwrap(),
            body,
            "the forged file was not kept"
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_partial_file_resumes_with_a_range_request() {
        let body = payload(250_000);
        let server = serve(body.clone(), Mode::Ranges);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("a.gguf");
        fs::write(part_path(&dest), &body[..100_000]).unwrap();
        let control = DownloadControl::new();
        download_file(
            &server.url,
            &dest,
            body.len() as u64,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap();
        assert_eq!(
            fs::read(&dest).unwrap(),
            body,
            "the resumed file is byte-identical"
        );
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("range: bytes=100000-"),
            "{}",
            requests[0]
        );
    }

    #[test]
    fn a_server_that_ignores_range_restarts_cleanly() {
        let body = payload(120_000);
        let server = serve(body.clone(), Mode::IgnoreRange);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("a.gguf");
        fs::write(part_path(&dest), &body[..50_000]).unwrap();
        let control = DownloadControl::new();
        download_file(
            &server.url,
            &dest,
            body.len() as u64,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap();
        assert_eq!(
            fs::read(&dest).unwrap(),
            body,
            "not the stale prefix plus a whole file"
        );
    }

    #[test]
    fn a_416_throws_the_part_file_away_and_starts_over() {
        let body = payload(90_000);
        let server = serve(body.clone(), Mode::RejectRange);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("a.gguf");
        fs::write(part_path(&dest), vec![9u8; 40_000]).unwrap();
        let control = DownloadControl::new();
        download_file(
            &server.url,
            &dest,
            body.len() as u64,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), body);
    }

    #[test]
    fn a_wrong_hash_deletes_the_file_and_reports_it() {
        let body = payload(80_000);
        let server = serve(body.clone(), Mode::Ranges);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("a.gguf");
        let control = DownloadControl::new();
        let wrong = "0".repeat(64);
        let err =
            download_file(&server.url, &dest, body.len() as u64, &wrong, &control).unwrap_err();
        assert!(err.to_string().contains("sha256"), "{err}");
        assert!(
            !dest.exists() && !part_path(&dest).exists(),
            "nothing unverified is left behind"
        );
    }

    #[test]
    fn a_complete_but_corrupt_part_file_is_rejected_without_a_request() {
        let body = payload(70_000);
        let server = serve(body.clone(), Mode::Ranges);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("a.gguf");
        let mut bad = body.clone();
        bad[10] ^= 0xff;
        fs::write(part_path(&dest), &bad).unwrap();
        let control = DownloadControl::new();
        let err = download_file(
            &server.url,
            &dest,
            body.len() as u64,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap_err();
        assert!(err.to_string().contains("sha256"));
        assert!(server.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn a_size_that_disagrees_with_the_catalogue_is_refused() {
        let body = payload(60_000);
        let server = serve(body.clone(), Mode::Ranges);
        let tmp = tempfile::tempdir().unwrap();
        let control = DownloadControl::new();
        let err = download_file(
            &server.url,
            &tmp.path().join("a.gguf"),
            61_000,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
    }

    #[test]
    fn pause_keeps_the_part_file_and_resume_finishes_it() {
        let body = payload(400_000);
        let server = serve(body.clone(), Mode::StallHalf);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("a.gguf");
        let control = Arc::new(DownloadControl::new());
        let (url, d2, c2, size, sha) = (
            server.url.clone(),
            dest.clone(),
            control.clone(),
            body.len() as u64,
            sha256_bytes(&body),
        );
        let worker = thread::spawn(move || download_file(&url, &d2, size, &sha, &c2));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while control.downloaded() < 150_000 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        control.pause();
        assert_eq!(worker.join().unwrap().unwrap(), DownloadOutcome::Paused);
        let kept = fs::metadata(part_path(&dest)).unwrap().len();
        assert!(kept >= 150_000 && kept < body.len() as u64, "{kept}");
        control.reset();
        let out = download_file(
            &server.url,
            &dest,
            body.len() as u64,
            &sha256_bytes(&body),
            &control,
        )
        .unwrap();
        assert!(matches!(out, DownloadOutcome::Completed(_)));
        assert_eq!(fs::read(&dest).unwrap(), body);
    }

    #[test]
    fn cancel_removes_the_part_file() {
        let body = payload(400_000);
        let server = serve(body.clone(), Mode::StallHalf);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("a.gguf");
        let control = Arc::new(DownloadControl::new());
        let (url, d2, c2, size, sha) = (
            server.url.clone(),
            dest.clone(),
            control.clone(),
            body.len() as u64,
            sha256_bytes(&body),
        );
        let worker = thread::spawn(move || download_file(&url, &d2, size, &sha, &c2));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while control.downloaded() < 100_000 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        control.cancel();
        assert_eq!(worker.join().unwrap().unwrap(), DownloadOutcome::Cancelled);
        assert!(!part_path(&dest).exists() && !dest.exists());
    }
}
