//! Auto-Import: watched folders whose media files are imported into the library.
//!
//! Each enabled folder gets a recursive `phoenix-watch` watcher on its own thread, and that
//! thread does *all* the disk work: the initial scan, stat calls, the "has this file stopped
//! changing" check and the exclusive-open probe. It hands settled files to the UI thread through
//! a per-watch `ready` queue; the UI thread (`sync_auto_import`, called from `on_poll`) only
//! reconciles watchers with the preferences (pure string work) and starts the normal off-thread
//! import with a batch.
//!
//! Rules this module enforces:
//! - Auto-imports never use the open folder. Each watch may route new items to its
//!   own target with folders and tags. A content match is left untouched.
//! - Suzaku's own data directory, the adopted Eagle library and any parent or child of either
//!   are refused (a watched parent of the data dir would re-import its own thumbnails forever).
//! - Only supported media files are imported, never Eagle/Suzaku internals (`*.info` folders,
//!   `*_thumbnail.*`, `*.library`).
//! - A per-watch "seen" index uses size and mtime on ordinary scans. After a change signal,
//!   check the worker's verified digest before trusting equal stamps. Only successful imports
//!   and duplicates advance the index, so an interrupted import is simply retried.
//!
//! Nothing runs in read-only mode or without an open library, and the original files are never
//! moved or deleted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use phoenix_protocol::WatchEvent;

use crate::library::ImportReport;
use crate::prefs_ext::WatchedFolder;
mod rules;
use crate::state::DesktopState;

/// Keep the worker's final content checks with the batch until its report arrives.
/// Reading the path again at acknowledgement could record the replacement as imported.
#[derive(Clone)]
pub(crate) struct WatchBatch {
    rules: rules::WatchBatch,
    verified: Arc<Mutex<HashMap<PathBuf, [u8; 32]>>>,
}

impl std::ops::Deref for WatchBatch {
    type Target = rules::WatchBatch;

    fn deref(&self) -> &Self::Target {
        &self.rules
    }
}

#[cfg(test)]
impl std::ops::DerefMut for WatchBatch {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rules
    }
}

impl WatchBatch {
    fn new<'a>(source: WatchedFolder, files: impl Iterator<Item = &'a Ready>) -> Self {
        Self {
            rules: rules::WatchBatch::new(source, files),
            verified: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(source: WatchedFolder, files: &[PathBuf]) -> Self {
        Self {
            rules: rules::WatchBatch::fixture(source, files),
            verified: Default::default(),
        }
    }

    pub(crate) fn verify_content(
        &self,
        root: &Path,
        path: &Path,
        expected: [u8; 32],
    ) -> Result<(), String> {
        self.rules.verify_content(root, path, expected)?;
        self.verified
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), expected);
        Ok(())
    }
}

/// A file must keep the same size and modification time for this long before it is imported.
pub const SETTLE_FOR: Duration = Duration::from_millis(1500);
/// How often the UI thread re-checks watch state while something is pending.
pub const RECHECK_EVERY: Duration = Duration::from_millis(500);
/// Watcher thread poll interval.
const WATCH_TICK: Duration = Duration::from_millis(200);
/// Files handed to one import run (progress and the seen index advance per batch).
const BATCH_LIMIT: usize = 500;
/// Stop starting content checks after this many bytes per tick. A single larger
/// file can still make progress. Ordinary scans never request a content check.
const RECHECK_BYTES: u64 = 64 * 1024 * 1024;
/// Directory entries one scan visits before giving up (a watched drive root, say).
const MAX_SCAN_ENTRIES: usize = 500_000;
/// Entries kept in one seen index.
const MAX_SEEN: usize = 400_000;

/// Names that are partial downloads or editor scratch files, never imported on their own.
pub fn is_transient_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || name.starts_with('~')
        || [
            ".tmp",
            ".part",
            ".partial",
            ".crdownload",
            ".download",
            ".swp",
            ".lock",
        ]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

// ── Path rules ───────────────────────────────────────────────────────────────────────────

/// A lexically cleaned path for comparison: `.`/`..` resolved, Windows verbatim prefix removed
/// and (on Windows) case folded. Pure string work, safe on the UI thread.
fn norm(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    #[cfg(windows)]
    let out = PathBuf::from(fold_windows_path_text(&out.to_string_lossy()));
    out
}

/// The comparison form of a Windows path's text: lower case (the file system is
/// case-insensitive), `\` separators, and the verbatim / device prefixes dropped so that
/// `\\?\C:\x`, `c:/x`, `C:\X` and `\\?\UNC\srv\share` / `\\srv\share` compare equal.
#[cfg(any(windows, test))]
fn fold_windows_path_text(text: &str) -> String {
    let lower = text.replace('/', "\\").to_lowercase();
    if let Some(rest) = lower.strip_prefix(r"\\?\unc\") {
        return format!(r"\\{rest}");
    }
    lower
        .strip_prefix(r"\\?\")
        .or_else(|| lower.strip_prefix(r"\\.\"))
        .map(str::to_string)
        .unwrap_or(lower)
}

/// Whether either path contains the other (or they are the same).
pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let (a, b) = (norm(a), norm(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// Whether `path` lies inside (or is) one of `roots`.
fn under_any(path: &Path, roots: &[PathBuf]) -> bool {
    let path = norm(path);
    roots.iter().any(|r| path.starts_with(norm(r)))
}

/// Folder or file names inside a watched folder that belong to Eagle / Suzaku libraries.
fn is_internal_component(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".library") || lower.ends_with(".info")
}

fn mtime_nanos(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// `(size, mtime)` of a regular file, `None` when it is gone or not a file.
fn stat_file(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| (meta.len(), mtime_nanos(&meta)))
}

/// Whether the file can be opened for reading while no one else holds it: on Windows an
/// exclusive (share mode 0) open, which fails while Explorer, robocopy or a browser still has it.
fn is_openable(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(path).is_ok()
    }
}

// ── Seen index ───────────────────────────────────────────────────────────────────────────

struct SeenFile {
    key: (u64, u64),
    // Older indexes have no digest. Re-import once on a change signal in that case.
    digest: Option<[u8; 32]>,
    // A pending check must survive restart without making the old stamp authoritative.
    recheck: bool,
}

/// Files already handled, one index per watched folder.
#[derive(Default)]
pub struct SeenIndex {
    // One queued or running revision per path. A live event invalidates its
    // acknowledgement even when the replacement preserves size and mtime.
    outstanding: HashMap<PathBuf, bool>,
    // Failed revisions are re-observed on the watcher thread after a delay. Never
    // save a failure to disk. A restart will pick it up during the initial scan.
    retry: std::collections::VecDeque<(Instant, Ready)>,
    map: HashMap<PathBuf, SeenFile>,
    file: Option<PathBuf>,
    /// Version of the last change, from [`SEEN_VERSION`]: monotonic across every index of the
    /// process, so a watcher restart (a new index over the same file) still orders after the
    /// writes of the index it replaced.
    version: u64,
    /// What has been written to `file`, shared by every index and snapshot of that file. A
    /// change is "dirty" until a write of at least its version really succeeded.
    disk: Arc<SeenDisk>,
}

/// Write state of one seen-index file.
#[derive(Default)]
struct SeenDisk {
    /// Version of the newest snapshot that reached the disk.
    written: AtomicU64,
    /// Serialises the writers (the watcher thread and the commit worker).
    writing: Mutex<()>,
}

/// Source of [`SeenIndex::version`] numbers.
static SEEN_VERSION: AtomicU64 = AtomicU64::new(0);

/// One [`SeenDisk`] per index file, so indexes created for the same file (a watcher restart,
/// the importer's commit) agree on what was written.
static SEEN_DISKS: Mutex<Vec<(PathBuf, Arc<SeenDisk>)>> = Mutex::new(Vec::new());

fn disk_for(file: &Path) -> Arc<SeenDisk> {
    let mut disks = SEEN_DISKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, disk)) = disks.iter().find(|(p, _)| p == file) {
        return Arc::clone(disk);
    }
    let disk = Arc::new(SeenDisk::default());
    disks.push((file.to_path_buf(), Arc::clone(&disk)));
    disk
}

/// A copy of a [`SeenIndex`] taken under its lock, written to disk *without* it: the UI thread
/// commits finished imports into the same index and must never wait on a disk write.
pub struct SeenSnapshot {
    file: PathBuf,
    text: String,
    version: u64,
    disk: Arc<SeenDisk>,
}

impl SeenSnapshot {
    /// Writes the snapshot unless a newer one already reached the disk. A failed write leaves
    /// the index dirty, so the next save tries again.
    fn write(self) {
        let _writing = self.disk.writing.lock().unwrap_or_else(|e| e.into_inner());
        if self.version <= self.disk.written.load(Ordering::Acquire) {
            return;
        }
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if phoenix_core::atomic_fs::write(
            &self.file,
            self.text.as_bytes(),
            phoenix_core::atomic_fs::WriteOptions::DURABLE,
        )
        .is_ok()
        {
            self.disk.written.store(self.version, Ordering::Release);
        }
    }
}

/// Persists `seen` if it changed: snapshot under the lock, write outside it.
fn save_seen(seen: &Mutex<SeenIndex>) {
    let snapshot = seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot_if_dirty();
    if let Some(snapshot) = snapshot {
        snapshot.write();
    }
}

impl SeenIndex {
    fn with_file(file: Option<PathBuf>) -> Self {
        let disk = file.as_deref().map(disk_for).unwrap_or_default();
        Self {
            map: HashMap::new(),
            file,
            outstanding: HashMap::new(),
            retry: Default::default(),
            version: 0,
            disk,
        }
    }

    /// Records a change under a fresh process-wide version.
    fn touch(&mut self) {
        self.version = SEEN_VERSION.fetch_add(1, Ordering::AcqRel) + 1;
    }

    /// Changes not yet on the disk.
    fn is_dirty(&self) -> bool {
        self.version > self.disk.written.load(Ordering::Acquire)
    }

    /// Merges the stored index in (entries already recorded this session win).
    fn load(&mut self) {
        let Some(file) = &self.file else { return };
        let Ok(text) = std::fs::read_to_string(file) else {
            return;
        };
        for line in text.lines().take(MAX_SEEN) {
            let mut parts = line.split('\t');
            let (Some(size), Some(mtime), Some(path)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if let (Ok(size), Ok(mtime)) = (size.parse(), mtime.parse()) {
                let digest = parts
                    .next()
                    .and_then(|s| STANDARD.decode(s).ok())
                    .and_then(|bytes| bytes.try_into().ok());
                self.map.entry(PathBuf::from(path)).or_insert(SeenFile {
                    key: (size, mtime),
                    digest,
                    recheck: parts.next() == Some("recheck"),
                });
            }
        }
    }

    fn matches(&self, path: &Path, key: (u64, u64)) -> bool {
        self.map
            .get(path)
            .is_some_and(|file| !file.recheck && file.key == key)
    }

    #[cfg(test)]
    fn insert(&mut self, path: PathBuf, key: (u64, u64)) {
        self.record(
            path,
            SeenFile {
                key,
                digest: None,
                recheck: false,
            },
        );
    }

    fn record(&mut self, path: PathBuf, file: SeenFile) {
        if self.map.len() < MAX_SEEN || self.map.contains_key(&path) {
            self.map.insert(path, file);
            self.touch();
        }
    }

    /// Drops entries under `root` that a full scan no longer found (deleted or renamed files).
    fn retain_scanned(&mut self, root: &Path, found: &HashSet<PathBuf>) {
        let before = self.map.len();
        self.map
            .retain(|p, _| !p.starts_with(root) || found.contains(p));
        if self.map.len() != before {
            self.touch();
        }
    }

    /// The text to write when something changed since the last snapshot (no disk access).
    fn snapshot_if_dirty(&mut self) -> Option<SeenSnapshot> {
        if !self.is_dirty() {
            return None;
        }
        let file = self.file.clone()?;
        let mut text = String::new();
        for (path, file) in &self.map {
            let p = path.to_string_lossy();
            if p.contains(['\n', '\t']) || (file.recheck && file.digest.is_none()) {
                continue;
            }
            let (size, mtime) = file.key;
            text.push_str(&format!("{size}\t{mtime}\t{p}"));
            if let Some(digest) = file.digest {
                text.push('\t');
                text.push_str(&STANDARD.encode(digest));
                if file.recheck {
                    text.push_str("\trecheck");
                }
            }
            text.push('\n');
        }
        Some(SeenSnapshot {
            file,
            text,
            version: self.version,
            disk: Arc::clone(&self.disk),
        })
    }
}

/// A stable short file name for one watched path (FNV-1a over its cleaned text).
fn seen_file_for(data_dir: &Path, watched: &Path) -> PathBuf {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in norm(watched).to_string_lossy().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    data_dir
        .join("auto_import")
        .join(format!("{hash:016x}.seen"))
}

// ── Watch core (runs on the watcher thread; plain data, testable without threads) ────────

/// A file that settled and is ready to import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub path: PathBuf,
    size: u64,
    mtime: u64,
}

#[derive(Clone, Copy)]
struct Stamp {
    key: (u64, u64),
    since: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Initial,
    Revalidate,
}

struct WatchCore {
    root: PathBuf,
    excluded: Vec<PathBuf>,
    settle: Duration,
    pending: BTreeMap<PathBuf, Stamp>,
    // Resume after the last probe so repeated events and busy files cannot
    // keep the tail of a large rescan waiting indefinitely.
    last_probe: PathBuf,
    restored: bool,
    /// Handed to the UI this session (whatever the import made of it): never queued again
    /// unless the file changes.
    emitted: HashMap<PathBuf, (u64, u64)>,
    seen: Arc<Mutex<SeenIndex>>,
}

impl WatchCore {
    fn new(
        root: PathBuf,
        excluded: Vec<PathBuf>,
        settle: Duration,
        seen: Arc<Mutex<SeenIndex>>,
    ) -> Self {
        Self {
            root,
            excluded,
            settle,
            pending: BTreeMap::new(),
            last_probe: PathBuf::new(),
            restored: false,
            emitted: HashMap::new(),
            seen,
        }
    }

    /// Whether `path` is a file Auto-Import may take: a supported media file that is not a
    /// scratch file, not inside an excluded root and not part of an Eagle/Suzaku library.
    fn accepts(&self, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if is_transient_name(name)
            || (!crate::library::is_supported_media_file(path)
                && !crate::funscript::pool::is_funscript_path(path))
        {
            return false;
        }
        if path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.to_ascii_lowercase().ends_with("_thumbnail"))
        {
            return false;
        }
        if under_any(path, &self.excluded) {
            return false;
        }
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            let name = part.as_os_str().to_str();
            if name.is_some_and(is_internal_component) {
                return false;
            }
            // Folders starting with a dot (`.git`, `.thumbnails`) are skipped by a scan, so a
            // live event inside one must be skipped too.
            if parts.peek().is_some() && name.is_some_and(|n| n.starts_with('.')) {
                return false;
            }
        }
        true
    }

    /// Starts (or restarts) the settle timer of `path` when it is new or its stat changed.
    fn observe(&mut self, path: PathBuf, now: Instant) {
        if !self.accepts(&path) {
            return;
        }
        let Some(key) = stat_file(&path) else { return };
        if key.0 == 0 {
            return;
        }
        if self.emitted.get(&path) == Some(&key)
            || self
                .seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .matches(&path, key)
        {
            self.pending.remove(&path);
            return;
        }
        match self.pending.get_mut(&path) {
            Some(stamp) if stamp.key == key => {}
            Some(stamp) => *stamp = Stamp { key, since: now },
            None => {
                self.pending.insert(path, Stamp { key, since: now });
            }
        }
    }

    /// Refuse linked components even if a directory changed since the walk.
    fn plain_path(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        let mut current = self.root.clone();
        phoenix_db::layout::require_plain(&current).is_ok()
            && relative.components().all(|part| {
                let Component::Normal(name) = part else {
                    return false;
                };
                current.push(name);
                phoenix_db::layout::require_plain(&current).is_ok()
            })
    }

    fn scan(&mut self, dir: &Path, now: Instant, stop: &AtomicBool, mode: Scan) {
        if stop.load(Ordering::Acquire) || !self.plain_path(dir) || under_any(dir, &self.excluded) {
            return;
        }
        if mode == Scan::Revalidate {
            // A queued child can also have vanished or become unreadable, in
            // which case the walk below cannot invalidate its acknowledgement.
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            for (path, changed) in &mut seen.outstanding {
                if path.starts_with(dir) {
                    *changed = true;
                }
            }
        }
        let mut found = HashSet::new();
        let mut visited = 0usize;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let Ok(entries) = std::fs::read_dir(&current) else {
                continue;
            };
            for entry in entries.flatten() {
                visited += 1;
                if visited > MAX_SCAN_ENTRIES || stop.load(Ordering::Acquire) {
                    return;
                }
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if !name.starts_with('.')
                        && !is_internal_component(&name)
                        && !under_any(&path, &self.excluded)
                    {
                        stack.push(path);
                    }
                } else if kind.is_file() && self.accepts(&path) {
                    if mode == Scan::Initial {
                        found.insert(path.clone());
                    } else {
                        // The directory may be the only event for a replaced subtree.
                        // Coalesce repeated signals without postponing settlement.
                        self.invalidate(&path);
                    }
                    self.observe(path, now);
                }
            }
        }
        if mode == Scan::Initial {
            let root = self.root.clone();
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain_scanned(&root, &found);
        }
    }

    // Either side of acknowledgement, keep only the digest as evidence.
    fn invalidate(&mut self, path: &Path) {
        self.emitted.remove(path);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(changed) = seen.outstanding.get_mut(path) {
            *changed = true;
        }
        if let Some(file) = seen.map.get_mut(path)
            && !file.recheck
        {
            file.recheck = true;
            seen.touch();
        }
    }

    fn handle(&mut self, event: WatchEvent, now: Instant, stop: &AtomicBool) {
        match event {
            WatchEvent::Created(p)
            | WatchEvent::Modified(p)
            | WatchEvent::Renamed { to: p, .. } => {
                if p.is_dir() {
                    // A folder moved or copied in: its files may never raise their own events.
                    self.scan(&p, now, stop, Scan::Revalidate);
                } else {
                    self.pending.remove(&p);
                    self.invalidate(&p);
                    self.observe(p, now);
                }
            }
            WatchEvent::Removed(p) => {
                self.pending.remove(&p);
                self.invalidate(&p);
                if p.is_dir() {
                    self.scan(&p, now, stop, Scan::Revalidate);
                }
            }
            // The OS dropped events (buffer overflow): re-walk everything.
            WatchEvent::RescanRequired { .. } => {
                let root = self.root.clone();
                self.scan(&root, now, stop, Scan::Revalidate);
            }
        }
    }

    fn retry_failed(&mut self, now: Instant) {
        let mut due = Vec::new();
        {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            while seen
                .retry
                .front()
                .is_some_and(|(deadline, _)| now >= *deadline)
            {
                due.push(seen.retry.pop_front().unwrap().1);
            }
        }
        for ready in due {
            if self.emitted.get(&ready.path) == Some(&(ready.size, ready.mtime)) {
                self.emitted.remove(&ready.path);
                self.observe(ready.path, now);
            }
        }
    }

    /// Returns the files that kept the same size and mtime for the settle time and can be
    /// opened; the rest keep waiting (a changed file restarts its timer).
    fn settled(&mut self, now: Instant) -> Vec<Ready> {
        use std::ops::Bound::{Excluded, Unbounded};

        let probes: Vec<_> = self
            .pending
            .range((Excluded(self.last_probe.clone()), Unbounded))
            .chain(self.pending.range(..=self.last_probe.clone()))
            .take(BATCH_LIMIT)
            .map(|(path, stamp)| (path.clone(), *stamp))
            .collect();
        let mut ready = Vec::new();
        let mut remaining = RECHECK_BYTES;
        for (path, stamp) in probes {
            if remaining == 0 {
                break;
            }
            self.last_probe.clone_from(&path);
            if now.saturating_duration_since(stamp.since) < self.settle {
                continue;
            }
            // Wait for the old report, including its verified digest. The watcher is
            // the only producer, so once outstanding is clear we can drop the lock
            // for all disk work without another revision being queued in between.
            let expected = {
                let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
                if seen.outstanding.contains_key(&path) {
                    continue;
                }
                seen.map
                    .get(&path)
                    .filter(|file| file.recheck && file.key.0 == stamp.key.0)
                    .and_then(|file| file.digest)
            };
            let Some(key) = stat_file(&path) else {
                self.pending.remove(&path);
                continue;
            };
            if key != stamp.key || key.0 == 0 || !self.plain_path(&path) || !is_openable(&path) {
                self.pending.insert(path, Stamp { key, since: now });
                continue;
            }
            if let Some(expected) = expected {
                remaining = remaining.saturating_sub(key.0);
                let Ok(actual) = phoenix_media::hash::blake3_file(&path) else {
                    self.pending.insert(path, Stamp { key, since: now });
                    continue;
                };
                if !self.plain_path(&path) || stat_file(&path) != Some(key) {
                    self.pending.insert(path, Stamp { key, since: now });
                    continue;
                }
                if actual == expected {
                    let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(file) = seen.map.get_mut(&path) {
                        file.key = key;
                        file.recheck = false;
                        self.restored = true;
                        self.pending.remove(&path);
                        continue;
                    }
                }
            }
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .outstanding
                .insert(path.clone(), false);
            self.pending.remove(&path);
            self.emitted.insert(path.clone(), key);
            ready.push(Ready {
                path,
                size: key.0,
                mtime: key.1,
            });
        }
        // A persisted recheck is conservative. Clear those markers together when
        // checks go idle, instead of rewriting the full index after each slice.
        if self.restored && (self.pending.is_empty() || remaining == RECHECK_BYTES) {
            self.seen.lock().unwrap_or_else(|e| e.into_inner()).touch();
            self.restored = false;
        }
        ready
    }
}

// ── Watcher thread ───────────────────────────────────────────────────────────────────────

/// Where a watcher is in its life, as seen from the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchState {
    Starting,
    Running,
    /// The watcher could not start or stopped. `permanent` failures are never retried.
    Failed {
        reason: String,
        permanent: bool,
    },
}

/// What Preferences shows next to a watched folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchStatus {
    /// Disabled, or nothing runs (no library, Read-Only Mode).
    Off,
    Starting,
    Watching,
    Failed(String),
}

/// Stops its watcher thread when dropped. Never waits for it: the loop notices within a tick
/// and a slow watch setup must not stall the UI thread.
struct WatchHandle {
    stop: Arc<AtomicBool>,
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
struct RunningWatch {
    path: String,
    /// The library this watch was started for (its data dir holds the seen index; a switch
    /// restarts the watch because the excluded roots change).
    library: PathBuf,
    _handle: Arc<WatchHandle>,
    state: Arc<Mutex<WatchState>>,
    ready: Arc<Mutex<Vec<Ready>>>,
    seen: Arc<Mutex<SeenIndex>>,
    failures: u32,
    retry_at: Option<Instant>,
}

impl RunningWatch {
    fn state(&self) -> WatchState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(5u64 << failures.min(4)).min(Duration::from_secs(60))
}

struct WatchSpec {
    root: PathBuf,
    excluded: Vec<PathBuf>,
    settle: Duration,
}

fn run_watcher(
    spec: WatchSpec,
    stop: &AtomicBool,
    state: &Mutex<WatchState>,
    ready: &Mutex<Vec<Ready>>,
    seen: &Arc<Mutex<SeenIndex>>,
    waker: Option<rune::Waker>,
) {
    // Every state change wakes the UI: it is what notices a failure and schedules the retry (or
    // refreshes Preferences) while the window is otherwise idle.
    let set = |s: WatchState| {
        *state.lock().unwrap_or_else(|e| e.into_inner()) = s;
        if let Some(wake) = &waker {
            wake();
        }
    };
    let fail = |reason: String, permanent: bool| {
        eprintln!("suzaku: auto-import {reason}");
        set(WatchState::Failed { reason, permanent });
    };
    let Ok(root) = spec.root.canonicalize() else {
        fail("folder not found".to_string(), false);
        return;
    };
    if !root.is_dir() {
        fail("not a folder".to_string(), false);
        return;
    }
    let excluded: Vec<PathBuf> = spec
        .excluded
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();
    if excluded.iter().any(|e| paths_overlap(&root, e)) {
        fail(
            "this folder holds or lies inside Suzaku's data or an imported library".to_string(),
            true,
        );
        return;
    }
    let mut watcher = match phoenix_watch::create_watcher(root.clone()) {
        Ok(w) => w,
        Err(e) => {
            fail(format!("cannot watch: {e}"), false);
            return;
        }
    };
    seen.lock().unwrap_or_else(|e| e.into_inner()).load();
    set(WatchState::Running);

    let mut core = WatchCore::new(root.clone(), excluded, spec.settle, Arc::clone(seen));
    core.scan(&root, Instant::now(), stop, Scan::Initial);
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        match watcher.poll_events() {
            Ok(events) => {
                for event in events {
                    core.handle(event, now, stop);
                }
            }
            Err(e) => {
                fail(format!("watcher stopped: {e}"), false);
                return;
            }
        }
        core.retry_failed(now);
        let settled = core.settled(now);
        if !settled.is_empty() {
            ready
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(settled);
            if let Some(wake) = &waker {
                wake();
            }
        }
        save_seen(seen);
        std::thread::sleep(WATCH_TICK);
    }
    save_seen(seen);
}

fn start_watch(
    path: &str,
    library: &Path,
    excluded: Vec<PathBuf>,
    data_dir: Option<&Path>,
    waker: Option<rune::Waker>,
    previous: Option<&RunningWatch>,
) -> RunningWatch {
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(WatchState::Starting));
    let ready = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(SeenIndex::with_file(
        data_dir.map(|d| seen_file_for(d, Path::new(path))),
    )));
    let spec = WatchSpec {
        root: PathBuf::from(path),
        excluded,
        settle: SETTLE_FOR,
    };
    let (t_stop, t_state, t_ready, t_seen) = (
        Arc::clone(&stop),
        Arc::clone(&state),
        Arc::clone(&ready),
        Arc::clone(&seen),
    );
    let spawned = std::thread::Builder::new()
        .name("suzaku-auto-import".into())
        .spawn(move || run_watcher(spec, &t_stop, &t_state, &t_ready, &t_seen, waker));
    if let Err(e) = spawned {
        *state.lock().unwrap_or_else(|e| e.into_inner()) = WatchState::Failed {
            reason: format!("cannot start the watcher thread: {e}"),
            permanent: false,
        };
    }
    RunningWatch {
        path: path.to_string(),
        library: library.to_path_buf(),
        _handle: Arc::new(WatchHandle { stop }),
        state,
        ready,
        seen,
        failures: previous.map_or(0, |p| p.failures),
        retry_at: None,
    }
}

/// Runtime (non-persisted) auto-import state.
#[derive(Clone, Default)]
pub struct AutoImportRuntime {
    pub(crate) editor: rules::WatchEditor,
    pub(crate) confirm_remove: Option<String>,
    pub(crate) active: Option<WatchBatch>,
    next_watch: usize,
    /// The import now running was started by a watched folder (picks the toast category).
    pub import_in_flight: bool,
    watchers: Vec<RunningWatch>,
    /// The batch of the running auto-import: committed to the seen indexes when it reports.
    in_flight: Vec<(Arc<Mutex<SeenIndex>>, Ready)>,
    /// Manual imports started while an auto-import was running: they wait their turn instead
    /// of being refused ([`DesktopState::sync_auto_import`] starts them).
    /// With the library each was meant for: a folder id means nothing in another library.
    queued_manual: Vec<(PathBuf, Vec<PathBuf>, Option<phoenix_core::FolderId>)>,
}

impl AutoImportRuntime {
    pub(crate) fn cancel_batch(&self) {
        if let Some(active) = &self.active {
            active.cancelled.store(true, Ordering::Release);
        }
    }

    fn cancel_watch(&self, path: &str) {
        if self
            .active
            .as_ref()
            .is_some_and(|job| job.source.path == path)
        {
            self.cancel_batch();
        }
    }

    pub(crate) fn abort_batch(&mut self) {
        self.active = None;
        self.import_in_flight = false;
        self.requeue_in_flight();
    }

    /// How many manual imports wait for their turn.
    #[cfg(test)]
    pub(crate) fn queued_len(&self) -> usize {
        self.queued_manual.len()
    }

    /// Puts the files of an auto-import batch that never started back at the front of the
    /// ready queue of the watcher they came from, so a refusal loses nothing.
    fn requeue_in_flight(&mut self) {
        for (seen, ready) in std::mem::take(&mut self.in_flight).into_iter().rev() {
            if let Some(watch) = self.watchers.iter().find(|w| Arc::ptr_eq(&w.seen, &seen)) {
                watch
                    .ready
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(0, ready);
            }
        }
    }

    pub(crate) fn queue_manual_import(
        &mut self,
        library: PathBuf,
        paths: Vec<PathBuf>,
        folder: Option<phoenix_core::FolderId>,
    ) {
        self.queued_manual.push((library, paths, folder));
    }

    /// Folders whose watcher is up and running.
    pub fn watching(&self) -> Vec<String> {
        self.watchers
            .iter()
            .filter(|w| w.state() == WatchState::Running)
            .map(|w| w.path.clone())
            .collect()
    }

    fn state_of(&self, path: &str) -> Option<WatchState> {
        self.watchers
            .iter()
            .find(|w| w.path == path)
            .map(RunningWatch::state)
    }
}

impl DesktopState {
    /// Roots Auto-Import must never watch or import from: the library's data directory (and,
    /// in the per-library layout, the whole Suzaku data dir above it) and the adopted Eagle
    /// library. Pure path work; the watcher thread canonicalises them again.
    fn auto_import_excluded_roots(&self) -> Vec<PathBuf> {
        let Some(lib) = &self.live_library else {
            return Vec::new();
        };
        let mut roots = Vec::new();
        roots.push(lib.data_dir().to_path_buf());
        if let Some(dir) = lib.db_path.parent() {
            roots.push(dir.to_path_buf());
            if let Some(top) = dir
                .parent()
                .filter(|p| p.file_name().is_some_and(|n| n == "libraries"))
                .and_then(Path::parent)
            {
                roots.push(top.to_path_buf());
            }
        }
        if let Some(root) = &lib.library_root {
            roots.push(root.clone());
        }
        roots
    }

    /// Why `path` may not be watched, if it may not.
    fn watch_refusal(&self, path: &Path) -> Option<&'static str> {
        self.auto_import_excluded_roots()
            .iter()
            .any(|root| paths_overlap(path, root))
            .then_some("Suzaku's own data and an imported library can't be watched (or a folder containing them)")
    }

    /// The enabled watched folders Auto-Import may run on right now (no disk access).
    fn desired_watch_folders(&self) -> Vec<String> {
        if self.live_library.is_none() || self.library_preparing.is_some() || self.is_read_only() {
            return Vec::new();
        }
        self.prefs
            .auto_import
            .folders
            .iter()
            .filter(|f| {
                f.enabled
                    && self.rule_problem(f).is_none()
                    && self.watch_refusal(Path::new(&f.path)).is_none()
            })
            .map(|f| f.path.clone())
            .collect()
    }

    /// What Preferences shows for `folder`.
    pub fn watch_status(&self, folder: &WatchedFolder) -> WatchStatus {
        if !folder.enabled || self.live_library.is_none() || self.is_read_only() {
            return WatchStatus::Off;
        }
        if let Some(reason) = self
            .rule_problem(folder)
            .or_else(|| self.watch_refusal(Path::new(&folder.path)))
        {
            return WatchStatus::Failed(reason.to_string());
        }
        match self.auto_import.state_of(&folder.path) {
            Some(WatchState::Running) => WatchStatus::Watching,
            Some(WatchState::Failed { reason, .. }) => WatchStatus::Failed(reason),
            _ => WatchStatus::Starting,
        }
    }

    /// Adds `path` to the watched folders (ignoring duplicates and refusing Suzaku's own
    /// directories). `true` when it was added.
    #[cfg(test)]
    pub fn add_watched_folder(&mut self, path: &Path) -> bool {
        self.create_watch(path, true)
    }

    /// Stages a new watch in the rule editor without persisting it until the user saves.
    pub(crate) fn configure_new_watch(&mut self, path: &Path) {
        if self.auto_import.editor.path.is_some() {
            self.auto_import.editor.error =
                Some("Save or cancel these rules before adding another watch.".into());
            return;
        }
        if self.live_library.is_none() {
            self.status_toast = Some("Open a library before adding a watch.".into());
            return;
        }
        let Some(text) = self.validate_new_watch(path) else {
            return;
        };
        let path_str = text.to_owned();
        if let Some(lib) = self.live_library.as_ref() {
            self.auto_import.editor = rules::WatchEditor::new_watch(path_str, lib);
        }
    }

    fn validate_new_watch<'a>(&mut self, path: &'a Path) -> Option<&'a str> {
        let Some(text) = path.to_str() else {
            self.status_toast = Some("Choose a folder with a readable path.".into());
            return None;
        };
        if self
            .prefs
            .auto_import
            .folders
            .iter()
            .any(|f| paths_overlap(Path::new(&f.path), path))
        {
            self.status_toast = Some("That folder overlaps an existing watch".to_string());
            return None;
        }
        if let Some(reason) = self.watch_refusal(path) {
            self.status_toast_filter = None;
            self.status_toast = Some(reason.to_string());
            return None;
        }
        Some(text)
    }

    #[cfg(test)]
    fn create_watch(&mut self, path: &Path, enabled: bool) -> bool {
        let Some(text) = self.validate_new_watch(path) else {
            return false;
        };
        self.prefs.auto_import.folders.push(WatchedFolder {
            path: text.into(),
            enabled,
            rules: self
                .live_library
                .as_ref()
                .map(|lib| crate::prefs_ext::WatchRules {
                    database: lib.db_path.clone(),
                    adopted: lib.library_root.clone(),
                    target: None,
                    mirror: false,
                    tags: Vec::new(),
                }),
        });
        if !self.prefs.save() {
            self.prefs.auto_import.folders.pop();
            self.status_toast = Some("Could not save the watched folder.".into());
            return false;
        }
        true
    }

    pub fn remove_watched_folder(&mut self, index: usize) {
        if index < self.prefs.auto_import.folders.len() {
            let removed = self.prefs.auto_import.folders.remove(index);
            if !self.prefs.save() {
                self.prefs.auto_import.folders.insert(index, removed);
                self.status_toast = Some("Could not remove the watched folder. Try again.".into());
                return;
            }
            let path = removed.path;
            self.auto_import.cancel_watch(&path);
            if self.auto_import.editor.path.as_deref() == Some(path.as_str()) {
                self.auto_import.editor = Default::default();
            }
            if self.auto_import.confirm_remove.as_deref() == Some(path.as_str()) {
                self.auto_import.confirm_remove = None;
            }
        }
    }

    pub fn toggle_watched_folder(&mut self, index: usize) {
        if let Some(f) = self.prefs.auto_import.folders.get_mut(index) {
            self.auto_import.cancel_watch(&f.path);
            f.enabled = !f.enabled;
            self.save_prefs();
        }
    }

    /// Reconciles the running watchers with the preferences (starting, retrying with backoff,
    /// or stopping them) and imports the files the watchers report as settled. No disk access
    /// on this thread; call from `on_poll`. Returns `true` when it wants to be polled again soon.
    pub fn sync_auto_import(&mut self, now: Instant) -> bool {
        // A manual import that arrived while an auto-import ran starts as soon as it ends.
        if !self.task_busy
            && !self.action_worker_busy()
            && !self.auto_import.queued_manual.is_empty()
        {
            let (library, paths, folder) = self.auto_import.queued_manual.remove(0);
            // Dropped when the library was switched meanwhile: the folder id would point
            // into a different library.
            if self
                .live_library
                .as_ref()
                .is_some_and(|l| l.db_path == library)
            {
                self.start_import(paths, folder);
            } else {
                // Said, not silently forgotten: those files were never imported.
                self.status_toast_filter = None;
                self.status_toast = Some(format!(
                    "{} queued for import {} not imported: the library was switched first. Import {} again.",
                    paths.len(),
                    if paths.len() == 1 {
                        "file was"
                    } else {
                        "files were"
                    },
                    if paths.len() == 1 { "it" } else { "them" },
                ));
            }
        }
        let queued = !self.auto_import.queued_manual.is_empty();
        let desired = self.desired_watch_folders();
        if let Some(job) = &self.auto_import.active
            && (!desired.contains(&job.source.path)
                || !self.prefs.auto_import.folders.contains(&job.source))
        {
            self.auto_import.cancel_batch();
        }
        let library = self.live_library.as_ref().map(|l| l.db_path.clone());
        let mut again = false;

        if let Some(library) = library.as_ref().filter(|_| !desired.is_empty()) {
            let excluded = self.auto_import_excluded_roots();
            let data_dir = library.parent().map(Path::to_path_buf);
            let previous = std::mem::take(&mut self.auto_import.watchers);
            let mut next = Vec::with_capacity(desired.len());
            for path in &desired {
                let existing = previous
                    .iter()
                    .find(|w| &w.path == path && &w.library == library);
                let Some(existing) = existing else {
                    again = true;
                    next.push(start_watch(
                        path,
                        library,
                        excluded.clone(),
                        data_dir.as_deref(),
                        self.waker.clone(),
                        None,
                    ));
                    continue;
                };
                let mut watch = existing.clone();
                match watch.state() {
                    WatchState::Running => {
                        watch.failures = 0;
                        watch.retry_at = None;
                    }
                    WatchState::Failed {
                        permanent: false, ..
                    } => {
                        let due = *watch
                            .retry_at
                            .get_or_insert_with(|| now + retry_delay(watch.failures));
                        if now >= due {
                            let failures = watch.failures + 1;
                            let mut fresh = start_watch(
                                path,
                                library,
                                excluded.clone(),
                                data_dir.as_deref(),
                                self.waker.clone(),
                                Some(&watch),
                            );
                            fresh.failures = failures;
                            watch = fresh;
                        }
                        again = true;
                    }
                    // The thread wakes the UI when it changes state, but a poll that cannot
                    // miss it costs nothing: keep looking while a watch is starting.
                    WatchState::Starting => again = true,
                    WatchState::Failed { .. } => {}
                }
                next.push(watch);
            }
            self.auto_import.watchers = next;
        } else {
            self.auto_import.watchers.clear();
            return queued;
        }

        // Hand settled files to the importer when it is free; otherwise leave them queued.
        // Not while an Action's worker writes: the files stay queued in their watchers and go
        // in on the first poll after the run.
        let can_import = !self.task_busy
            && !self.action_worker_busy()
            && !self.is_read_only()
            && self.live_library.is_some();
        let mut backlog = false;
        if can_import {
            // One watch per batch keeps rules, failures and seen stamps together.
            // Rotate the starting point so a busy source cannot starve other watches.
            let count = self.auto_import.watchers.len();
            for offset in 0..count {
                let index = (self.auto_import.next_watch + offset) % count;
                let watch = &self.auto_import.watchers[index];
                let mut queue = watch.ready.lock().unwrap_or_else(|e| e.into_inner());
                let take = queue.len().min(BATCH_LIMIT);
                if take == 0 {
                    continue;
                }
                let Some(source) = self
                    .prefs
                    .auto_import
                    .folders
                    .iter()
                    .find(|f| f.path == watch.path)
                else {
                    continue;
                };
                let batch: Vec<_> = queue
                    .drain(..take)
                    .map(|r| (Arc::clone(&watch.seen), r))
                    .collect();
                drop(queue);
                self.auto_import.next_watch = (index + 1) % count;
                let paths = batch.iter().map(|(_, r)| r.path.clone()).collect();
                self.auto_import.active = Some(WatchBatch::new(
                    source.clone(),
                    batch.iter().map(|(_, r)| r),
                ));
                self.auto_import.import_in_flight = true;
                self.auto_import.in_flight = batch;
                self.start_import(paths, None);
                if !self.task_busy && self.auto_import.import_in_flight {
                    self.auto_import.abort_batch();
                }
                backlog = true;
                break;
            }
        } else {
            backlog = self
                .auto_import
                .watchers
                .iter()
                .any(|w| !w.ready.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        }
        again || backlog || queued
    }

    /// Only confirmed new files and duplicates advance the seen index. A missing result
    /// is retried like a failure, never silently acknowledged.
    pub(crate) fn commit_auto_import(&mut self, report: &ImportReport) {
        let batch = self.auto_import.active.take();
        let verified = batch
            .as_ref()
            .map(|job| job.verified.lock().unwrap_or_else(|e| e.into_inner()));
        let successful: HashSet<_> = report
            .new_files
            .iter()
            .chain(&report.duplicate_files)
            .map(|(p, _)| p)
            .chain(&report.funscript_paths)
            .collect();
        let failed: HashSet<&PathBuf> = report.failed.iter().map(|(p, _)| p).collect();
        let mut touched: Vec<Arc<Mutex<SeenIndex>>> = Vec::new();
        for (seen, ready) in std::mem::take(&mut self.auto_import.in_flight) {
            let mut index = seen.lock().unwrap_or_else(|e| e.into_inner());
            let recheck = index.outstanding.remove(&ready.path) == Some(true);
            if failed.contains(&ready.path) || !successful.contains(&ready.path) {
                if recheck {
                    // The watcher already restarted settling the replacement.
                    continue;
                }
                index
                    .retry
                    .push_back((Instant::now() + Duration::from_secs(30), ready));
                continue;
            }
            let digest = verified.as_ref().and_then(|v| v.get(&ready.path)).copied();
            index.record(
                ready.path,
                SeenFile {
                    key: (ready.size, ready.mtime),
                    digest,
                    recheck,
                },
            );
            drop(index);
            if !touched.iter().any(|t| Arc::ptr_eq(t, &seen)) {
                touched.push(seen);
            }
        }
        // Persist from a worker: the watcher thread may already have stopped (folder disabled,
        // library switched), and the UI thread must not write to disk.
        if !touched.is_empty() {
            let _ = std::thread::Builder::new()
                .name("suzaku-seen-save".into())
                .spawn(move || touched.iter().for_each(|seen| save_seen(seen)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::FolderId;

    fn temp(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("suzaku-auto-import-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_png(path: &Path, shade: u8) {
        let mut img = image::RgbImage::new(6, 6);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([shade, (x * 30) as u8, (y * 30) as u8]);
        }
        img.save(path).expect("png");
    }

    fn core_for(root: &Path, excluded: Vec<PathBuf>) -> WatchCore {
        WatchCore::new(
            root.to_path_buf(),
            excluded,
            Duration::ZERO,
            Arc::new(Mutex::new(SeenIndex::default())),
        )
    }

    fn no_stop() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn same_stamp_event_during_or_after_commit_requeues_new_and_duplicate_imports() {
        for duplicate in [false, true] {
            for early in [false, true] {
                let root = temp("same-stamp-event");
                let path = root.join("one.png");
                std::fs::write(&path, b"first").unwrap();
                let mtime = path.metadata().unwrap().modified().unwrap();
                let mut core = core_for(&root, vec![]);
                let now = Instant::now();
                core.observe(path.clone(), now);
                let ready = core.settled(now).pop().unwrap();
                let mut state = DesktopState::default();
                state
                    .auto_import
                    .in_flight
                    .push((core.seen.clone(), ready.clone()));
                let mut report = ImportReport::default();
                let results = if duplicate {
                    &mut report.duplicate_files
                } else {
                    &mut report.new_files
                };
                results.push((path.clone(), phoenix_core::ItemId(1)));

                // A was verified. B arrives before A's result, but a debounced
                // event can reach the watcher on either side of that result.
                std::fs::write(&path, b"other").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
                let changed = |core: &mut WatchCore| {
                    core.handle(WatchEvent::Modified(path.clone()), now, &no_stop())
                };
                if early {
                    changed(&mut core);
                    assert!(core.settled(now).is_empty());
                }
                state.commit_auto_import(&report);
                if !early {
                    changed(&mut core);
                }
                assert!(
                    !core
                        .seen
                        .lock()
                        .unwrap()
                        .matches(&path, (ready.size, ready.mtime))
                );
                let replacement = core.settled(now).pop().unwrap();
                assert_eq!(replacement, ready);
                state
                    .auto_import
                    .in_flight
                    .push((core.seen.clone(), replacement));
                state.commit_auto_import(&report);
                assert!(
                    core.seen
                        .lock()
                        .unwrap()
                        .matches(&path, (ready.size, ready.mtime))
                );
                core.observe(path, now);
                assert!(core.settled(now).is_empty());
                let _ = std::fs::remove_dir_all(root);
            }
        }
    }

    #[test]
    fn folder_swap_and_overflow_recheck_verified_children_on_both_sides_of_commit() {
        for early in [false, true] {
            for event in ["created", "modified", "renamed", "overflow"] {
                let tmp = tempfile::tempdir().unwrap();
                let root = tmp.path().join("incoming");
                let set = root.join("set");
                let replacement = tmp.path().join("next");
                let paths = ["new.png", "nested/duplicate.png", "unchanged.png"];
                let mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
                for dir in [&set, &replacement] {
                    std::fs::create_dir_all(dir.join("nested")).unwrap();
                    for name in paths {
                        let changed = dir == &replacement && name != "unchanged.png";
                        let path = dir.join(name);
                        std::fs::write(&path, if changed { b"other" } else { b"first" }).unwrap();
                        std::fs::File::options()
                            .write(true)
                            .open(path)
                            .unwrap()
                            .set_modified(mtime)
                            .unwrap();
                    }
                }
                let signal = match event {
                    "created" => WatchEvent::Created(set.clone()),
                    "modified" => WatchEvent::Modified(set.clone()),
                    "renamed" => WatchEvent::Renamed {
                        from: replacement.clone(),
                        to: set.clone(),
                    },
                    _ => WatchEvent::RescanRequired {
                        reason: "overflow".into(),
                    },
                };
                let mut core = core_for(&root, vec![]);
                let now = Instant::now();
                core.scan(&root, now, &no_stop(), Scan::Initial);
                let first = core.settled(now);
                assert_eq!(first.len(), 3);
                let mut state = DesktopState::default();
                let verify = |state: &mut DesktopState, files: &[Ready]| {
                    let source = WatchedFolder {
                        path: root.to_string_lossy().into_owned(),
                        enabled: true,
                        rules: None,
                    };
                    let job = WatchBatch::new(source, files.iter());
                    state.auto_import.active = Some(job.clone());
                    let mut report = ImportReport::default();
                    for ready in files {
                        let path = &ready.path;
                        let digest = phoenix_media::hash::blake3_file(path).unwrap();
                        job.verify_content(&root, path, digest).unwrap();
                        let results = if path.ends_with("new.png") {
                            &mut report.new_files
                        } else {
                            &mut report.duplicate_files
                        };
                        results.push((path.clone(), phoenix_core::ItemId(1)));
                    }
                    report
                };
                let report = verify(&mut state, &first);
                for ready in &first {
                    state
                        .auto_import
                        .in_flight
                        .push((core.seen.clone(), ready.clone()));
                }
                std::fs::rename(&set, tmp.path().join("old")).unwrap();
                std::fs::rename(&replacement, &set).unwrap();
                for ready in &first {
                    assert_eq!(stat_file(&ready.path), Some((ready.size, ready.mtime)));
                }
                if early {
                    core.handle(signal.clone(), now, &no_stop());
                    assert!(core.settled(now).is_empty());
                }
                state.commit_auto_import(&report);
                if !early {
                    core.handle(signal.clone(), now, &no_stop());
                }
                let second = core.settled(now);
                assert_eq!(second.len(), 2, "{event}, early={early}");
                for name in &paths[..2] {
                    assert!(second.iter().any(|ready| ready.path == set.join(name)));
                }
                let report = verify(&mut state, &second);
                for ready in second {
                    state.auto_import.in_flight.push((core.seen.clone(), ready));
                }
                core.handle(signal.clone(), now, &no_stop());
                state.commit_auto_import(&report);
                assert!(core.settled(now).is_empty());
                core.handle(signal, now, &no_stop());
                assert!(core.settled(now).is_empty());
                assert!(core.pending.is_empty());
                let seen = core.seen.lock().unwrap();
                assert!(seen.outstanding.is_empty());
                for ready in first {
                    assert!(seen.matches(&ready.path, (ready.size, ready.mtime)));
                }
            }
        }
    }

    #[test]
    fn ordinary_scans_skip_seen_files_and_overflow_checks_them_in_bounded_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("incoming");
        std::fs::create_dir(&root).unwrap();
        let file = tmp.path().join("index.seen");
        let mut index = SeenIndex::with_file(Some(file.clone()));
        for n in 0..=BATCH_LIMIT {
            let path = root.join(format!("{n}.png"));
            std::fs::write(&path, b"photo").unwrap();
            let key = stat_file(&path).unwrap();
            index.record(
                path,
                SeenFile {
                    key,
                    digest: Some(phoenix_media::hash::blake3_bytes(b"photo")),
                    recheck: false,
                },
            );
        }
        index.snapshot_if_dirty().unwrap().write();
        let mut restarted = SeenIndex::with_file(Some(file.clone()));
        restarted.load();
        let mut core = core_for(&root, vec![]);
        core.seen = Arc::new(Mutex::new(restarted));
        let now = Instant::now();
        core.scan(&root, now, &no_stop(), Scan::Initial);
        assert!(core.pending.is_empty());
        core.handle(
            WatchEvent::RescanRequired {
                reason: "overflow".into(),
            },
            now,
            &no_stop(),
        );
        assert!(core.settled(now).is_empty());
        assert_eq!(core.pending.len(), 1);
        // Even if an overflow repeats, the last child gets a turn.
        let tail = core.pending.keys().next().unwrap().clone();
        core.scan(&root, now, &no_stop(), Scan::Revalidate);
        assert!(core.settled(now).is_empty());
        assert!(!core.pending.contains_key(&tail));
        assert_eq!(core.pending.len(), 1);
        save_seen(&core.seen);
        let mut resumed = SeenIndex::with_file(Some(file));
        resumed.load();
        let mut core = core_for(&root, vec![]);
        core.seen = Arc::new(Mutex::new(resumed));
        core.scan(&root, now, &no_stop(), Scan::Initial);
        assert_eq!(core.pending.len(), 1);
        assert!(core.settled(now).is_empty());
        assert!(core.pending.is_empty());
    }

    #[test]
    fn retry_reobserves_unconfirmed_revisions_without_retrying_newer_successes() {
        let root = temp("retry-revision");
        let file = root.join("one.png");
        std::fs::write(&file, b"watch").unwrap();
        let mut core = core_for(&root, vec![]);
        let now = Instant::now();
        core.observe(file.clone(), now);
        let ready = core.settled(now).pop().unwrap();
        let mut state = DesktopState::default();
        state
            .auto_import
            .in_flight
            .push((Arc::clone(&core.seen), ready.clone()));
        state.commit_auto_import(&ImportReport::default());
        core.retry_failed(now);
        assert!(core.settled(now).is_empty());
        let later = Instant::now() + Duration::from_secs(60);
        core.retry_failed(later);
        assert_eq!(core.settled(later), std::slice::from_ref(&ready));
        state
            .auto_import
            .in_flight
            .push((Arc::clone(&core.seen), ready));
        state.commit_auto_import(&ImportReport::default());
        std::fs::write(&file, b"a new revision").unwrap();
        core.observe(file, later);
        assert_eq!(core.settled(later).len(), 1);
        core.retry_failed(later);
        assert!(core.settled(later).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn watch_rules_round_trip_and_pause_on_library_change_or_read_only() {
        let legacy: WatchedFolder =
            serde_json::from_str(r#"{"path":"Inbox","enabled":true}"#).unwrap();
        assert!(legacy.rules.is_none());
        let root = temp("watch-editor");
        let lib = crate::state::test_adopted_eagle_library("watch-editor");
        let mut s = DesktopState {
            live_library: Some(lib.clone()),
            ..Default::default()
        };
        s.configure_new_watch(&root);
        assert!(s.desired_watch_folders().is_empty());
        s.auto_import.editor.tags = rune::TextEdit::new(" Cats, Dogs, cats , , 東京");
        s.auto_import.editor.mirror = true;
        s.save_watch();
        assert_eq!(s.desired_watch_folders().len(), 1);
        let bytes = serde_json::to_vec(&s.prefs.auto_import).unwrap();
        s.prefs.auto_import = serde_json::from_slice(&bytes).unwrap();
        let rules = s.prefs.auto_import.folders[0].rules.as_ref().unwrap();
        assert_eq!(rules.tags, ["Cats", "Dogs", "東京"]);
        assert!(rules.mirror);
        s.prefs.read_only_mode = true;
        assert!(s.desired_watch_folders().is_empty());
        s.prefs.read_only_mode = false;
        s.edit_watch(0, false);
        s.live_library = Some(crate::state::test_adopted_eagle_library("watch-other"));
        s.save_watch();
        assert!(s.auto_import.editor.error.is_some());
        assert!(s.desired_watch_folders().is_empty());
        s.live_library = Some(lib);
        assert_eq!(s.desired_watch_folders().len(), 1);
        assert!(!s.add_watched_folder(&root.join("Nested")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn queued_watch_cannot_escape_the_root_or_import_a_replaced_file() {
        let root = temp("watch-path").canonicalize().unwrap();
        let path = root.join("a.png");
        std::fs::write(&path, b"old").unwrap();
        let source = WatchedFolder {
            path: root.to_str().unwrap().into(),
            enabled: true,
            rules: None,
        };
        let batch = WatchBatch::fixture(source, std::slice::from_ref(&path));
        assert!(batch.check(&root, &path).is_ok());
        assert!(batch.check(&root.join("Elsewhere"), &path).is_err());
        std::fs::write(&path, b"changed").unwrap();
        assert!(batch.check(&root, &path).is_err());
        #[cfg(unix)]
        {
            let other = root.join("other.png");
            std::fs::rename(&path, &other).unwrap();
            std::os::unix::fs::symlink(other, &path).unwrap();
            let batch = WatchBatch::fixture(batch.source.clone(), std::slice::from_ref(&path));
            assert!(batch.check(&root, &path).is_err());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn two_ready_watches_dispatch_separately_and_keep_their_targets() {
        let lib = crate::state::test_adopted_eagle_library("two-watches");
        let mut state = DesktopState {
            live_library: Some(lib.clone()),
            ..Default::default()
        };
        let mut targets = Vec::new();
        let mut roots = Vec::new();
        for (index, name) in ["Camera", "Downloads"].into_iter().enumerate() {
            let root = temp(name).canonicalize().unwrap();
            let path = root.join("file.png");
            write_png(&path, if index == 0 { 31 } else { 48 });
            let (size, mtime) = stat_file(&path).unwrap();
            let target = lib.create_folder(name, None).unwrap();
            targets.push(target.id);
            state.configure_new_watch(&root);
            state.auto_import.editor.target = Some((&target).into());
            state.folders.push(target);
            state.save_watch();
            assert!(state.auto_import.editor.error.is_none());
            state.auto_import.watchers.push(RunningWatch {
                path: root.to_str().unwrap().into(),
                library: lib.db_path.clone(),
                _handle: Arc::new(WatchHandle {
                    stop: Arc::new(AtomicBool::new(false)),
                }),
                state: Arc::new(Mutex::new(WatchState::Running)),
                ready: Arc::new(Mutex::new(vec![Ready { path, size, mtime }])),
                seen: Default::default(),
                failures: 0,
                retry_at: None,
            });
            roots.push(root);
        }
        state.sync_auto_import(Instant::now());
        assert_eq!(lib.folder_direct_count(targets[0]), 1);
        assert_eq!(lib.folder_direct_count(targets[1]), 0);
        state.sync_auto_import(Instant::now());
        assert_eq!(lib.folder_direct_count(targets[0]), 1);
        assert_eq!(lib.folder_direct_count(targets[1]), 1);
        for root in roots {
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn partial_downloads_and_hidden_files_are_skipped() {
        for name in [
            ".DS_Store",
            "a.crdownload",
            "b.PART",
            "~lock.png",
            "c.tmp",
            "x.swp",
        ] {
            assert!(is_transient_name(name), "{name}");
        }
        for name in ["a.png", "clip.mp4", "photo.jpeg"] {
            assert!(!is_transient_name(name), "{name}");
        }
    }

    #[test]
    fn only_supported_media_internals_and_thumbnails_are_filtered_out() {
        let root = temp("accepts");
        let core = core_for(&root, vec![root.join("skip")]);
        for ok in ["a.png", "b.JPG", "clip.mp4", "sub/c.webp"] {
            assert!(core.accepts(&root.join(ok)), "{ok}");
        }
        for bad in [
            "setup.exe",
            "disk.iso",
            "bundle.zip",
            "notes.txt",
            "metadata.json",
            "pic_thumbnail.png",
            "X.info/pic.png",
            "Cosplay.library/images/a.png",
            "skip/inside.png",
        ] {
            assert!(!core.accepts(&root.join(bad)), "{bad} must be refused");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_growing_file_is_not_settled_until_size_and_mtime_stop_changing() {
        let dir = temp("settle");
        let file = dir.join("a.png");
        std::fs::write(&file, b"1").unwrap();
        let mut core = core_for(&dir, vec![]);
        core.settle = Duration::from_millis(1000);
        let t0 = Instant::now();
        core.observe(file.clone(), t0);
        assert!(core.settled(t0 + Duration::from_millis(500)).is_empty());
        // The file grows: the timer restarts even after the first window elapsed.
        std::fs::write(&file, b"12345").unwrap();
        assert!(core.settled(t0 + Duration::from_millis(1200)).is_empty());
        assert!(core.pending.contains_key(&file));
        let ready = core.settled(t0 + Duration::from_millis(2300));
        assert_eq!(ready.len(), 1, "stable for a full window: {ready:?}");
        assert_eq!(ready[0].size, 5);
        // Handed out once: the same unchanged file is never queued again this session.
        core.observe(file.clone(), t0 + Duration::from_secs(10));
        assert!(core.pending.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescan_required_re_reads_the_folder_and_finds_files_the_events_missed() {
        let dir = temp("rescan");
        write_png(&dir.join("missed.png"), 5);
        std::fs::write(dir.join("readme.txt"), b"x").unwrap();
        let mut core = core_for(&dir, vec![]);
        assert!(core.pending.is_empty());
        core.handle(
            WatchEvent::RescanRequired {
                reason: "overflow".into(),
            },
            Instant::now(),
            &no_stop(),
        );
        assert_eq!(
            core.pending.len(),
            1,
            "only the media file: {:?}",
            core.pending.keys()
        );
        assert!(core.pending.keys().next().unwrap().ends_with("missed.png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_seen_unchanged_file_is_skipped_but_a_changed_one_is_not() {
        let dir = temp("seen");
        let file = dir.join("a.png");
        write_png(&file, 9);
        let index_file = dir.join("idx").join("w.seen");
        let seen = Arc::new(Mutex::new(SeenIndex::with_file(Some(index_file.clone()))));
        let key = stat_file(&file).unwrap();
        seen.lock().unwrap().insert(file.clone(), key);
        save_seen(&seen);

        // A restart: a fresh index loads the stored entries.
        let restarted = Arc::new(Mutex::new(SeenIndex::with_file(Some(index_file))));
        restarted.lock().unwrap().load();
        let mut core = WatchCore::new(dir.clone(), vec![], Duration::ZERO, restarted);
        core.scan(&dir, Instant::now(), &no_stop(), Scan::Initial);
        assert!(
            core.pending.is_empty(),
            "unchanged and seen: not re-imported"
        );
        write_png(&file, 10);
        core.scan(&dir, Instant::now(), &no_stop(), Scan::Initial);
        assert_eq!(core.pending.len(), 1, "a changed file is processed again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropping_a_watch_handle_never_waits_for_the_thread() {
        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        drop(WatchHandle {
            stop: Arc::clone(&stop),
        });
        assert!(stop.load(Ordering::Acquire));
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn adding_removing_and_toggling_watched_folders_persist_and_dedupe() {
        let mut s = DesktopState::default();
        assert!(s.add_watched_folder(Path::new("/tmp/inbox")));
        assert!(
            !s.add_watched_folder(Path::new("/tmp/inbox")),
            "no duplicates"
        );
        s.toggle_watched_folder(0);
        assert!(!s.prefs.auto_import.folders[0].enabled);
        s.remove_watched_folder(0);
        assert!(s.prefs.auto_import.folders.is_empty());
    }

    #[test]
    fn no_watchers_run_without_a_library_or_in_read_only_mode() {
        let mut s = DesktopState::default();
        s.add_watched_folder(&std::env::temp_dir());
        assert!(s.desired_watch_folders().is_empty(), "no live library");
        assert!(!s.sync_auto_import(Instant::now()));
        assert!(s.auto_import.watching().is_empty());
    }

    #[test]
    fn suzakus_data_dir_the_eagle_library_and_their_parents_and_children_are_refused() {
        let mut s = DesktopState::default();
        let lib = crate::state::test_adopted_eagle_library("refuse");
        let data_dir = lib.db_path.parent().unwrap().to_path_buf();
        let eagle = lib.library_root.clone().unwrap();
        s.live_library = Some(lib);
        for refused in [
            data_dir.clone(),
            data_dir.join("uploads"),
            data_dir.join("uploads").join("X.info"),
            data_dir.parent().unwrap().to_path_buf(),
            eagle.clone(),
            eagle.join("images"),
            eagle.join("images").join("A.info"),
            // On Windows the root must include the fixture's drive.
            data_dir.ancestors().last().unwrap().to_path_buf(),
        ] {
            assert!(
                !s.add_watched_folder(&refused),
                "{} must be refused",
                refused.display()
            );
        }
        assert!(s.prefs.auto_import.folders.is_empty());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .contains("can't be watched")
        );
        let unrelated = temp("elsewhere");
        assert!(
            s.add_watched_folder(&unrelated),
            "an unrelated folder is fine"
        );
        assert_eq!(s.desired_watch_folders().len(), 1);
        // A stale preference that points at a forbidden folder never starts a watcher.
        s.prefs.auto_import.folders.push(WatchedFolder {
            path: data_dir.to_string_lossy().into_owned(),
            enabled: true,
            rules: None,
        });
        assert_eq!(s.desired_watch_folders().len(), 1);
        assert!(matches!(
            s.watch_status(&s.prefs.auto_import.folders[1].clone()),
            WatchStatus::Failed(_)
        ));
        let _ = std::fs::remove_dir_all(&unrelated);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn a_watcher_that_cannot_start_reports_failure_and_is_retried() {
        let mut s = DesktopState {
            live_library: Some(crate::state::test_adopted_eagle_library("retry")),
            ..DesktopState::default()
        };
        let missing = std::env::temp_dir().join(format!("suzaku-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        assert!(s.add_watched_folder(&missing));
        let t0 = Instant::now();
        s.sync_auto_import(t0);
        // The thread reports the missing folder.
        let mut failed = false;
        for _ in 0..100 {
            if matches!(
                s.watch_status(&s.prefs.auto_import.folders[0].clone()),
                WatchStatus::Failed(_)
            ) {
                failed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(failed, "a missing folder is a failure, not 'watching'");
        assert!(s.auto_import.watching().is_empty(), "honest count");
        // It comes back: after the backoff the watcher restarts and then runs.
        std::fs::create_dir_all(&missing).unwrap();
        assert!(
            s.sync_auto_import(t0 + Duration::from_secs(1)),
            "retry is pending"
        );
        assert!(
            s.auto_import.watching().is_empty(),
            "not retried before the backoff"
        );
        s.sync_auto_import(t0 + Duration::from_secs(30));
        let mut up = false;
        for _ in 0..200 {
            if s.auto_import.watching().len() == 1 {
                up = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(up, "the watcher was retried and is now running");
        let _ = std::fs::remove_dir_all(&missing);
    }

    /// The whole pipeline: a folder is watched while another Suzaku folder is open; new files
    /// and a content duplicate are imported, filed nowhere, and only media is taken.
    #[test]
    fn auto_import_takes_only_media_and_never_files_into_the_open_folder() {
        use phoenix_core::ItemId;
        let mut s = DesktopState::default();
        let lib = crate::state::test_adopted_eagle_library("e2e");
        let data_dir = lib.db_path.parent().unwrap().to_path_buf();
        let open_folder = lib.create_folder("Open Folder", None).expect("folder").id;
        s.live_library = Some(Arc::clone(&lib));

        // One item that already exists, imported by hand into the open folder's sibling.
        let manual = temp("manual");
        write_png(&manual.join("existing.png"), 77);
        let existing = lib
            .import_files(&[manual.join("existing.png")], None, |_, _| {})
            .imported[0];

        let inbox = temp("inbox");
        write_png(&inbox.join("fresh.png"), 33);
        std::fs::copy(
            manual.join("existing.png"),
            inbox.join("dupe of existing.png"),
        )
        .unwrap();
        std::fs::write(inbox.join("setup.exe"), b"MZ").unwrap();
        std::fs::write(inbox.join("notes.txt"), b"hi").unwrap();
        std::fs::write(inbox.join("half.png.part"), b"x").unwrap();

        // The user is looking at a real folder when the watcher starts.
        s.active_view = crate::state::ActiveView::SetDetail;
        s.active_folder = Some(FolderId(open_folder.0));
        assert!(
            s.import_target_folder().is_some(),
            "precondition: a folder is open"
        );
        assert!(s.add_watched_folder(&inbox));

        let mut imported = false;
        for _ in 0..300 {
            s.sync_auto_import(Instant::now());
            let total = lib.library_counts().total_items;
            if total >= 2 && s.auto_import.in_flight.is_empty() {
                imported = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            imported,
            "fresh.png never arrived (counts: {:?})",
            lib.library_counts()
        );
        // Give any stray extra batch time to show up, then assert exactness.
        std::thread::sleep(Duration::from_millis(1800));
        s.sync_auto_import(Instant::now());
        assert_eq!(
            lib.library_counts().total_items,
            2,
            "existing + fresh only: no exe/txt/part"
        );
        assert_eq!(
            lib.folder_direct_count(open_folder),
            0,
            "nothing is filed into the open folder, new or duplicate"
        );
        // Ids come from the transactional allocator (not necessarily 0 and 1): look at every
        // item that exists.
        let mut seen = 0;
        for id in 0..64 {
            if let Some((item, _)) = lib.get_item_detail(ItemId(id)).unwrap() {
                seen += 1;
                assert!(
                    item.folders.is_empty(),
                    "item {id} was filed: {:?}",
                    item.folders
                );
            }
        }
        assert_eq!(seen, 2, "both items were checked");
        assert!(
            lib.get_item_detail(existing)
                .unwrap()
                .unwrap()
                .0
                .folders
                .is_empty()
        );
        // The batch was committed to the seen index (and is persisted on the watcher thread).
        assert!(s.auto_import.in_flight.is_empty());

        let _ = std::fs::remove_dir_all(&inbox);
        let _ = std::fs::remove_dir_all(&manual);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn a_failed_import_is_not_recorded_as_seen() {
        let seen = Arc::new(Mutex::new(SeenIndex::default()));
        let mut s = DesktopState::default();
        let ok = Ready {
            path: PathBuf::from("/in/ok.png"),
            size: 1,
            mtime: 2,
        };
        let bad = Ready {
            path: PathBuf::from("/in/bad.png"),
            size: 3,
            mtime: 4,
        };
        s.auto_import.in_flight = vec![
            (Arc::clone(&seen), ok.clone()),
            (Arc::clone(&seen), bad.clone()),
        ];
        s.commit_auto_import(&ImportReport {
            new_files: vec![(ok.path.clone(), phoenix_core::ItemId(1))],
            failed: vec![(bad.path.clone(), "cannot read".into())],
            ..ImportReport::default()
        });
        let seen = seen.lock().unwrap();
        assert!(seen.matches(&ok.path, (1, 2)));
        assert!(
            !seen.matches(&bad.path, (3, 4)),
            "a failed file is retried on the next start"
        );
    }

    #[test]
    fn a_watcher_that_fails_to_start_wakes_an_idle_ui_and_is_retried_through_poll() {
        use std::sync::atomic::AtomicUsize;
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let mut s = DesktopState {
            live_library: Some(crate::state::test_adopted_eagle_library("wake")),
            waker: Some(Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            })),
            ..DesktopState::default()
        };
        let missing =
            std::env::temp_dir().join(format!("suzaku-wake-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        assert!(s.add_watched_folder(&missing));
        let t0 = Instant::now();
        // The first poll starts the watcher; it is not Running yet, so the UI keeps looking.
        assert!(
            s.sync_auto_import(t0),
            "a starting watch asks to be polled again"
        );
        // The failure itself wakes the UI (no other event is coming on an idle window).
        let mut woken = false;
        for _ in 0..200 {
            if wakes.load(Ordering::SeqCst) > 0 {
                woken = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(woken, "the failing watcher must wake the UI thread");
        // The poll that wakes then schedules the retry (`true`) instead of going quiet.
        assert!(
            s.sync_auto_import(t0 + Duration::from_millis(10)),
            "retry scheduled"
        );
        std::fs::create_dir_all(&missing).unwrap();
        assert!(s.sync_auto_import(t0 + Duration::from_secs(60)));
        let mut up = false;
        for _ in 0..200 {
            if s.auto_import.watching().len() == 1 {
                up = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(up, "retried and running");
        let _ = std::fs::remove_dir_all(&missing);
    }

    #[test]
    fn live_events_inside_hidden_folders_are_skipped_like_scans() {
        let root = temp("hidden");
        let core = core_for(&root, vec![]);
        assert!(core.accepts(&root.join("a.png")));
        assert!(core.accepts(&root.join("sub/a.png")));
        assert!(!core.accepts(&root.join(".git/a.png")));
        assert!(!core.accepts(&root.join("sub/.thumbnails/a.png")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn committing_a_batch_saves_the_seen_index_even_when_no_watcher_runs() {
        let dir = temp("commit-save");
        let index_file = dir.join("idx").join("w.seen");
        let seen = Arc::new(Mutex::new(SeenIndex::with_file(Some(index_file.clone()))));
        let mut s = DesktopState::default();
        s.auto_import.in_flight = vec![(
            Arc::clone(&seen),
            Ready {
                path: PathBuf::from("/in/a.png"),
                size: 1,
                mtime: 2,
            },
        )];
        s.commit_auto_import(&ImportReport {
            duplicate_files: vec![(PathBuf::from("/in/a.png"), phoenix_core::ItemId(1))],
            ..Default::default()
        });
        let mut text = String::new();
        for _ in 0..200 {
            if let Ok(t) = std::fs::read_to_string(&index_file) {
                text = t;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            text.contains("/in/a.png"),
            "persisted from a worker: {text:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_older_snapshot_never_overwrites_a_newer_file() {
        let dir = temp("snapshot-order");
        let index_file = dir.join("w.seen");
        let mut index = SeenIndex::with_file(Some(index_file.clone()));
        index.insert(PathBuf::from("/a.png"), (1, 1));
        let older = index.snapshot_if_dirty().unwrap();
        index.insert(PathBuf::from("/b.png"), (2, 2));
        let newer = index.snapshot_if_dirty().unwrap();
        newer.write();
        older.write();
        let text = std::fs::read_to_string(&index_file).unwrap();
        assert!(text.contains("/b.png") && text.contains("/a.png"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_write_keeps_the_index_dirty_so_the_next_save_retries() {
        let dir = temp("write-fails");
        // The index file lies under a regular file: the write cannot succeed.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let bad = blocker.join("w.seen");
        let seen = Arc::new(Mutex::new(SeenIndex::with_file(Some(bad.clone()))));
        seen.lock().unwrap().insert(PathBuf::from("/a.png"), (1, 1));
        save_seen(&seen);
        assert!(
            seen.lock().unwrap().snapshot_if_dirty().is_some(),
            "the failed write must not mark the change as saved"
        );
        // The obstacle goes away: the next save writes it.
        std::fs::remove_file(&blocker).unwrap();
        save_seen(&seen);
        assert!(std::fs::read_to_string(&bad).unwrap().contains("/a.png"));
        assert!(
            seen.lock().unwrap().snapshot_if_dirty().is_none(),
            "now clean"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restarted_watch_orders_its_writes_after_the_old_ones() {
        let dir = temp("restart-order");
        let file = dir.join("w.seen");
        let mut old = SeenIndex::with_file(Some(file.clone()));
        old.insert(PathBuf::from("/old.png"), (1, 1));
        let old_snapshot = old.snapshot_if_dirty().unwrap();
        // The watcher restarted: a new index over the same file records a later change.
        let mut fresh = SeenIndex::with_file(Some(file.clone()));
        fresh.insert(PathBuf::from("/fresh.png"), (2, 2));
        let fresh_snapshot = fresh.snapshot_if_dirty().unwrap();
        fresh_snapshot.write();
        // The old index's commit worker finishes late: it must not overwrite the newer file.
        old_snapshot.write();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("/fresh.png"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_ui_thread_can_commit_while_a_snapshot_is_being_written() {
        // Snapshotting copies under the lock; the write itself holds no lock on the index.
        let seen = Arc::new(Mutex::new(SeenIndex::with_file(Some(
            temp("lock-free-write").join("w.seen"),
        ))));
        seen.lock().unwrap().insert(PathBuf::from("/a.png"), (1, 1));
        let snapshot = seen.lock().unwrap().snapshot_if_dirty().unwrap();
        let guard_free = seen.try_lock().is_ok();
        assert!(guard_free, "no lock is held once the snapshot is taken");
        snapshot.write();
    }

    #[test]
    fn auto_import_waits_while_an_action_worker_writes_and_then_imports() {
        let mut s = DesktopState::default();
        let lib = crate::state::test_adopted_eagle_library("action-wait");
        let data_dir = lib.db_path.parent().unwrap().to_path_buf();
        s.live_library = Some(Arc::clone(&lib));
        let inbox = temp("action-wait-inbox");
        write_png(&inbox.join("later.png"), 91);
        assert!(s.add_watched_folder(&inbox));
        // An Action's worker is writing: the watcher settles the file, but nothing is drained
        // into the importer (it would be refused, and the batch lost).
        s.actions.worker_in_flight = true;
        for _ in 0..80 {
            s.sync_auto_import(Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            lib.library_counts().total_items,
            0,
            "nothing imported mid-run"
        );
        assert!(
            s.auto_import.in_flight.is_empty(),
            "no batch taken and lost"
        );
        assert!(
            s.auto_import
                .watchers
                .iter()
                .any(|w| !w.ready.lock().unwrap().is_empty()),
            "the settled file is still queued in its watcher"
        );
        // The run ends: the very next polls import it.
        s.actions.worker_in_flight = false;
        let mut imported = false;
        for _ in 0..200 {
            s.sync_auto_import(Instant::now());
            if lib.library_counts().total_items == 1 && s.auto_import.in_flight.is_empty() {
                imported = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(imported, "later.png was imported after the run");
        let _ = std::fs::remove_dir_all(&inbox);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn a_batch_the_importer_refused_goes_back_to_its_watcher_queue() {
        let seen = Arc::new(Mutex::new(SeenIndex::default()));
        let ready = Arc::new(Mutex::new(vec![Ready {
            path: PathBuf::from("/in/third.png"),
            size: 1,
            mtime: 1,
        }]));
        let mut runtime = AutoImportRuntime::default();
        runtime.watchers.push(RunningWatch {
            path: "/in".into(),
            library: PathBuf::from("/lib/suzaku.db"),
            _handle: Arc::new(WatchHandle {
                stop: Arc::new(AtomicBool::new(false)),
            }),
            state: Arc::new(Mutex::new(WatchState::Running)),
            ready: Arc::clone(&ready),
            seen: Arc::clone(&seen),
            failures: 0,
            retry_at: None,
        });
        runtime.in_flight = vec![
            (
                Arc::clone(&seen),
                Ready {
                    path: PathBuf::from("/in/first.png"),
                    size: 1,
                    mtime: 1,
                },
            ),
            (
                Arc::clone(&seen),
                Ready {
                    path: PathBuf::from("/in/second.png"),
                    size: 1,
                    mtime: 1,
                },
            ),
        ];
        runtime.requeue_in_flight();
        assert!(runtime.in_flight.is_empty());
        let queued: Vec<PathBuf> = ready
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.path.clone())
            .collect();
        assert_eq!(
            queued,
            vec![
                PathBuf::from("/in/first.png"),
                PathBuf::from("/in/second.png"),
                PathBuf::from("/in/third.png")
            ],
            "back in order, ahead of what arrived since"
        );
    }

    #[test]
    fn a_manual_import_during_an_auto_import_is_queued_not_refused() {
        let mut s = DesktopState {
            live_library: Some(crate::state::test_adopted_eagle_library("queue")),
            ..DesktopState::default()
        };
        s.task_busy = true;
        s.auto_import.import_in_flight = true;
        s.start_import(vec![PathBuf::from("/manual/a.png")], None);
        assert_eq!(s.auto_import.queued_manual.len(), 1);
        assert!(s.status_toast.as_deref().unwrap_or("").contains("Queued"));
        // While the auto-import still runs the queue waits (and keeps the poll alive)…
        assert!(s.sync_auto_import(Instant::now()));
        assert_eq!(s.auto_import.queued_manual.len(), 1);
        // …and the next poll after it finished starts the queued import.
        s.task_busy = false;
        s.auto_import.import_in_flight = false;
        s.sync_auto_import(Instant::now());
        assert!(s.auto_import.queued_manual.is_empty());
        // A queued import is dropped when the library was switched meanwhile.
        s.task_busy = true;
        s.auto_import.import_in_flight = true;
        s.start_import(vec![PathBuf::from("/manual/c.png")], Some(FolderId(7)));
        assert_eq!(s.auto_import.queued_manual.len(), 1);
        s.live_library = Some(crate::state::test_adopted_eagle_library("queue-other"));
        s.task_busy = false;
        s.auto_import.import_in_flight = false;
        s.sync_auto_import(Instant::now());
        assert!(s.auto_import.queued_manual.is_empty());
        assert!(!s.task_busy, "nothing was started for the other library");
        let toast = s.status_toast.clone().unwrap_or_default();
        assert!(
            toast.contains("1 queued for import file was not imported")
                || toast.contains("queued for import"),
            "{toast}"
        );
        // A plain busy task (an export) is still refused, not queued.
        s.task_busy = true;
        s.start_import(vec![PathBuf::from("/manual/b.png")], None);
        assert!(s.auto_import.queued_manual.is_empty());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap_or("")
                .contains("still running")
        );
    }

    #[test]
    fn every_windows_spelling_of_a_path_folds_to_one_form() {
        let c = fold_windows_path_text;
        assert_eq!(c(r"C:\Data\Eagle.library"), c(r"c:\data\eagle.library"));
        assert_eq!(c(r"\\?\C:\Data\Eagle.library"), c(r"c:/data/eagle.library"));
        assert_eq!(c(r"\\.\C:\Data"), c(r"C:\DATA"));
        assert_eq!(
            c(r"\\?\UNC\NAS\Share\Eagle.library"),
            c(r"\\nas\share\eagle.library")
        );
        assert_eq!(c(r"\\?\UNC\NAS\Share"), r"\\nas\share");
        assert_ne!(c(r"C:\Data"), c(r"D:\Data"));
        assert_ne!(c(r"\\nas\share\a"), c(r"\\nas\share2\a"));
    }

    /// The real interactive path: a waker is set, so the import runs on a worker thread and
    /// its result is folded in by `drain_aux`, as `on_poll` does.
    #[test]
    fn auto_import_through_the_worker_thread_commits_and_persists_the_seen_index() {
        let mut s = DesktopState::default();
        let lib = crate::state::test_adopted_eagle_library("worker");
        let data_dir = lib.db_path.parent().unwrap().to_path_buf();
        s.live_library = Some(Arc::clone(&lib));
        s.waker = Some(Arc::new(|| {}));
        let inbox = temp("worker-inbox");
        write_png(&inbox.join("worker.png"), 99);
        assert!(s.add_watched_folder(&inbox));
        let mut done = false;
        for _ in 0..600 {
            s.sync_auto_import(Instant::now());
            s.drain_aux();
            if lib.library_counts().total_items >= 1
                && s.auto_import.in_flight.is_empty()
                && !s.auto_import.import_in_flight
                && !s.task_busy
            {
                done = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(done, "counts: {:?}", lib.library_counts());
        // The batch was committed and written by a worker: the seen file holds the path.
        let seen_file = seen_file_for(&data_dir, &inbox);
        let mut text = String::new();
        for _ in 0..200 {
            if let Ok(t) = std::fs::read_to_string(&seen_file)
                && t.contains("worker.png")
            {
                text = t;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            text.contains("worker.png"),
            "seen index not persisted: {text:?}"
        );
        let _ = std::fs::remove_dir_all(&inbox);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn toggling_or_removing_another_watch_preserves_watch_editor_edits() {
        let root_a = temp("preserve-a");
        let root_b = temp("preserve-b");
        let lib = crate::state::test_adopted_eagle_library("preserve-editor");
        let data_dir = lib.db_path.parent().unwrap().to_path_buf();
        let mut s = DesktopState {
            live_library: Some(lib),
            ..Default::default()
        };
        assert!(s.add_watched_folder(&root_a));
        assert!(s.add_watched_folder(&root_b));
        let path_a = root_a.to_str().unwrap().to_owned();
        let path_b = root_b.to_str().unwrap().to_owned();

        s.edit_watch(0, false);
        s.auto_import.editor.tags = rune::TextEdit::new("DraftTag");
        s.auto_import.editor.mirror = true;

        // Opening a second editor must not replace an unsaved draft.
        s.edit_watch(1, false);
        assert_eq!(s.auto_import.editor.path.as_deref(), Some(path_a.as_str()));
        assert_eq!(s.auto_import.editor.tags.text, "DraftTag");

        // Toggling another watch preserves the active editor draft.
        s.toggle_watched_folder(1);
        assert_eq!(s.auto_import.editor.path.as_deref(), Some(path_a.as_str()));
        assert_eq!(s.auto_import.editor.tags.text, "DraftTag");
        assert!(s.auto_import.editor.mirror);

        // Toggling the edited watch itself also preserves the active editor draft.
        s.toggle_watched_folder(0);
        assert_eq!(s.auto_import.editor.path.as_deref(), Some(path_a.as_str()));
        assert_eq!(s.auto_import.editor.tags.text, "DraftTag");
        assert!(s.auto_import.editor.mirror);

        // Removing another watch clears its confirmation state and preserves the editor draft.
        s.auto_import.confirm_remove = Some(path_b);
        s.remove_watched_folder(1);
        assert!(s.auto_import.confirm_remove.is_none());
        assert_eq!(s.prefs.auto_import.folders.len(), 1);
        assert_eq!(s.auto_import.editor.path.as_deref(), Some(path_a.as_str()));
        assert_eq!(s.auto_import.editor.tags.text, "DraftTag");
        assert!(s.auto_import.editor.mirror);

        // Removing the watch currently being edited clears the editor.
        s.auto_import.confirm_remove = Some(path_a);
        s.remove_watched_folder(0);
        assert!(s.auto_import.confirm_remove.is_none());
        assert!(s.auto_import.editor.path.is_none());
        assert!(s.prefs.auto_import.folders.is_empty());

        let _ = std::fs::remove_dir_all(&root_a);
        let _ = std::fs::remove_dir_all(&root_b);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn staging_a_new_watch_does_not_persist_until_saved_and_discards_cleanly() {
        let root = temp("staged-new-watch");
        let lib = crate::state::test_adopted_eagle_library("staged-new-watch");
        let data_dir = lib.db_path.parent().unwrap().to_path_buf();
        let mut s = DesktopState {
            live_library: Some(lib),
            ..Default::default()
        };
        let root_str = root.to_str().unwrap().to_owned();

        // Staging a new watch populates the editor without adding a paused folder to preferences.
        s.configure_new_watch(&root);
        assert!(s.prefs.auto_import.folders.is_empty());
        assert!(s.auto_import.editor.enable);
        assert_eq!(
            s.auto_import.editor.path.as_deref(),
            Some(root_str.as_str())
        );

        // Canceling the editor leaves no orphan paused watch.
        s.auto_import.editor = Default::default();
        assert!(s.prefs.auto_import.folders.is_empty());

        // Closing Settings discards both the staged watch and any pending removal confirmation.
        s.configure_new_watch(&root);
        s.auto_import.confirm_remove = Some("/tmp/stale".into());
        s.close_settings();
        assert!(s.prefs.auto_import.folders.is_empty());
        assert!(s.auto_import.editor.path.is_none());
        assert!(s.auto_import.confirm_remove.is_none());

        // Saving a staged watch persists and enables it with the chosen rules.
        s.configure_new_watch(&root);
        s.auto_import.editor.tags = rune::TextEdit::new("Inbox, Scans");
        s.auto_import.editor.mirror = true;
        s.save_watch();
        assert!(s.auto_import.editor.path.is_none());
        assert!(s.auto_import.editor.error.is_none());
        assert_eq!(s.prefs.auto_import.folders.len(), 1);
        let saved = &s.prefs.auto_import.folders[0];
        assert_eq!(saved.path, root_str);
        assert!(saved.enabled);
        let rules = saved.rules.as_ref().unwrap();
        assert_eq!(rules.tags, ["Inbox", "Scans"]);
        assert!(rules.mirror);

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn saving_a_staged_watch_rejects_library_change_or_overlap_without_adding() {
        let root = temp("staged-invalid");
        let nested = root.join("Nested");
        std::fs::create_dir_all(&nested).unwrap();
        let lib = crate::state::test_adopted_eagle_library("staged-invalid-a");
        let other_lib = crate::state::test_adopted_eagle_library("staged-invalid-b");
        let data_dir_a = lib.db_path.parent().unwrap().to_path_buf();
        let data_dir_b = other_lib.db_path.parent().unwrap().to_path_buf();
        let mut s = DesktopState {
            live_library: Some(lib.clone()),
            ..Default::default()
        };

        // Library change before save keeps the error in editor.error and adds nothing.
        s.configure_new_watch(&root);
        s.live_library = Some(other_lib);
        s.save_watch();
        assert!(s.auto_import.editor.error.is_some());
        assert!(s.prefs.auto_import.folders.is_empty());

        // Overlapping watch added before save keeps the error in editor.error and adds nothing.
        s.live_library = Some(lib);
        assert!(s.add_watched_folder(&nested));
        s.save_watch();
        assert!(s.auto_import.editor.error.is_some());
        assert_eq!(s.prefs.auto_import.folders.len(), 1);
        assert_eq!(
            s.prefs.auto_import.folders[0].path,
            nested.to_str().unwrap()
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(data_dir_a);
        let _ = std::fs::remove_dir_all(data_dir_b);
    }
}
