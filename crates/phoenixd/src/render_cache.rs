//! Unified bounded in-memory LRU cache ([`ByteLruCache`]), in-flight request coalescing
//! ([`SingleFlight`]), and bounded atomic disk cache ([`DiskRenderCache`]) for daemon media
//! renders (PDF pages, SVG/SVGZ thumbnails, PSD thumbnails, and strictly in-memory video scrub
//! previews).
//!
//! # Privacy invariant
//! Password-protected items MUST NEVER be read from or written to [`DiskRenderCache`], and video
//! scrub previews live strictly in memory (with protected items bypassing even the shared
//! in-memory cache).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::hash::Hash;
use std::io::Read as _;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use phoenix_core::atomic_fs::{self, WriteOptions};
use tokio::sync::watch;

/// Shared encoded render payload stored in memory and disk caches (`image/webp`, `image/jpeg`,
/// or `image/png`).
#[derive(Clone, Debug)]
pub(crate) struct CachedRender {
    pub mime: &'static str,
    pub bytes: Arc<[u8]>,
}

/// Clonable error propagated across single-flight followers when a render fails or saturates.
#[derive(Clone, Debug)]
pub(crate) enum RenderFailure {
    NotFound(String),
    Internal(String),
    Busy {
        message: &'static str,
        retry_after: &'static str,
    },
}

/// Reports the byte weight accounted against a [`ByteLruCache`]'s byte budget.
pub(crate) trait ByteWeighted {
    fn byte_len(&self) -> usize;
}

impl ByteWeighted for CachedRender {
    fn byte_len(&self) -> usize {
        self.bytes.len()
    }
}

impl ByteWeighted for Arc<[u8]> {
    fn byte_len(&self) -> usize {
        self.len()
    }
}

impl ByteWeighted for Vec<u8> {
    fn byte_len(&self) -> usize {
        self.len()
    }
}

impl ByteWeighted for usize {
    fn byte_len(&self) -> usize {
        0
    }
}

// ---------------------------------------------------------------------------------------------
// ByteLruCache<K, V> — O(1) entry- and byte-bounded LRU cache (zero unsafe)
// ---------------------------------------------------------------------------------------------

struct Node<K, V> {
    key: K,
    value: V,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Generic O(1) LRU cache enforcing both a maximum entry count and a maximum byte budget.
///
/// Uses an indexed doubly-linked list backed by a slab `Vec` so `get`, `insert`, `remove`, and
/// eviction all run in O(1) time with zero `unsafe`.
pub(crate) struct ByteLruCache<K, V> {
    map: HashMap<K, usize>,
    nodes: Vec<Option<Node<K, V>>>,
    free: Vec<usize>,
    /// Least recently used node (eviction head).
    head: Option<usize>,
    /// Most recently used node (insertion / touch tail).
    tail: Option<usize>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for ByteLruCache<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ByteLruCache")
            .field("len", &self.map.len())
            .field("total_bytes", &self.total_bytes)
            .field("max_entries", &self.max_entries)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

impl<K, V> ByteLruCache<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Creates an LRU cache bounded by both `max_entries` and `max_bytes`.
    pub(crate) fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            total_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    /// Creates an entry-count-bounded LRU cache with an unbounded byte budget (`usize::MAX`).
    pub(crate) fn with_max_entries(max_entries: usize) -> Self {
        Self::with_limits(max_entries, usize::MAX)
    }

    /// Looks up `key`, promoting it to most recently used on hit, and returns a shared reference.
    pub(crate) fn get_ref<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.map.get(key)?;
        self.move_to_tail(idx);
        self.nodes[idx].as_ref().map(|n| &n.value)
    }

    /// Looks up `key`, promoting it to most recently used on hit, and returns a cloned value.
    pub(crate) fn get<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        V: Clone,
    {
        self.get_ref(key).cloned()
    }

    /// Looks up `key` without modifying recency order.
    #[cfg(test)]
    pub(crate) fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.map.get(key)?;
        self.nodes[idx].as_ref().map(|n| &n.value)
    }

    /// Inserts `(key, value)` using [`ByteWeighted::byte_len`] as its byte weight.
    ///
    /// Returns `true` if inserted, or `false` if skipped (e.g. `max_entries == 0` or the single
    /// entry exceeds `max_bytes`). An oversized brand-new key never evicts existing entries.
    pub(crate) fn insert(&mut self, key: K, value: V) -> bool
    where
        V: ByteWeighted,
    {
        let byte_len = value.byte_len();
        self.insert_sized(key, value, byte_len)
    }

    /// Inserts `(key, value)` with an explicit `byte_len` weight.
    pub(crate) fn insert_sized(&mut self, key: K, value: V, byte_len: usize) -> bool {
        if let Some(prev_idx) = self.map.remove(&key) {
            self.unlink_and_free(prev_idx);
        }
        if self.max_entries == 0 || byte_len > self.max_bytes {
            return false;
        }
        while self.map.len() >= self.max_entries
            || self.total_bytes.saturating_add(byte_len) > self.max_bytes
        {
            let Some(oldest_idx) = self.head else {
                break;
            };
            if let Some(node) = self.unlink_and_free(oldest_idx) {
                self.map.remove(&node.key);
            }
        }
        let idx = self.alloc_node(Node {
            key: key.clone(),
            value,
            bytes: byte_len,
            prev: self.tail,
            next: None,
        });
        if let Some(tail) = self.tail {
            if let Some(tail_node) = self.nodes[tail].as_mut() {
                tail_node.next = Some(idx);
            }
        } else {
            self.head = Some(idx);
        }
        self.tail = Some(idx);
        self.total_bytes = self.total_bytes.saturating_add(byte_len);
        self.map.insert(key, idx);
        true
    }

    /// Removes `key` from the cache, returning its previous value if present.
    pub(crate) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.map.remove(key)?;
        self.unlink_and_free(idx).map(|node| node.value)
    }

    /// Removes all entries from the cache and resets byte accounting to zero.
    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
        self.total_bytes = 0;
    }

    /// Removes every entry for which `predicate` returns `false`.
    #[cfg(test)]
    pub(crate) fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&K, &V) -> bool,
    {
        let mut cursor = self.head;
        while let Some(idx) = cursor {
            let (next, keep) = match self.nodes[idx].as_ref() {
                Some(node) => (node.next, predicate(&node.key, &node.value)),
                None => break,
            };
            if !keep && let Some(node) = self.unlink_and_free(idx) {
                self.map.remove(&node.key);
            }
            cursor = next;
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    fn alloc_node(&mut self, node: Node<K, V>) -> usize {
        if let Some(idx) = self.free.pop() {
            self.nodes[idx] = Some(node);
            idx
        } else {
            let idx = self.nodes.len();
            self.nodes.push(Some(node));
            idx
        }
    }

    fn unlink_and_free(&mut self, idx: usize) -> Option<Node<K, V>> {
        let node = self.nodes[idx].take()?;
        if let Some(prev) = node.prev {
            if let Some(prev_node) = self.nodes[prev].as_mut() {
                prev_node.next = node.next;
            }
        } else {
            self.head = node.next;
        }
        if let Some(next) = node.next {
            if let Some(next_node) = self.nodes[next].as_mut() {
                next_node.prev = node.prev;
            }
        } else {
            self.tail = node.prev;
        }
        self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
        self.free.push(idx);
        Some(node)
    }

    fn move_to_tail(&mut self, idx: usize) {
        if self.tail == Some(idx) {
            return;
        }
        let (prev, next) = match self.nodes[idx].as_ref() {
            Some(node) => (node.prev, node.next),
            None => return,
        };
        if let Some(p) = prev {
            if let Some(p_node) = self.nodes[p].as_mut() {
                p_node.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(n) = next
            && let Some(n_node) = self.nodes[n].as_mut()
        {
            n_node.prev = prev;
        }
        let old_tail = self.tail;
        if let Some(t) = old_tail
            && let Some(t_node) = self.nodes[t].as_mut()
        {
            t_node.next = Some(idx);
        } else {
            self.head = Some(idx);
        }
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = old_tail;
            node.next = None;
        }
        self.tail = Some(idx);
    }
}

// ---------------------------------------------------------------------------------------------
// SingleFlight<K, V, E> — concurrent request coalescing with cancellation/panic safety
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum FlightOutcome<V, E> {
    Ready(Result<V, E>),
    Aborted,
}

/// Result observed by a follower waiting on an in-flight leader.
#[derive(Debug)]
pub(crate) enum FlightWaitOutcome<V, E> {
    Ready(Result<V, E>),
    /// The leader was dropped or panicked before completing; the follower should retry.
    Aborted,
}

/// Role returned by [`SingleFlight::begin`].
pub(crate) enum FlightRole<K, V, E>
where
    K: Eq + Hash + Clone,
{
    Leader(LeaderGuard<K, V, E>),
    Follower(FlightWaiter<V, E>),
}

type FlightMap<K, V, E> = Arc<Mutex<HashMap<K, watch::Receiver<Option<FlightOutcome<V, E>>>>>>;

/// Coalesces concurrent identical async/blocking render requests keyed by `K` so only one leader
/// executes the render while followers wait on its broadcast result without consuming semaphore
/// permits.
pub(crate) struct SingleFlight<K, V, E> {
    in_flight: FlightMap<K, V, E>,
}

impl<K, V, E> Default for SingleFlight<K, V, E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, E> SingleFlight<K, V, E> {
    pub(crate) fn new() -> Self {
        Self {
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    pub(crate) fn in_flight_count(&self) -> usize {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl<K, V, E> SingleFlight<K, V, E>
where
    K: Eq + Hash + Clone,
    V: Clone,
    E: Clone,
{
    /// Claims leadership for `key` if no flight is active, or subscribes as a follower to the
    /// active leader's result channel.
    pub(crate) fn begin(&self, key: K) -> FlightRole<K, V, E> {
        let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rx) = map.get(&key) {
            return FlightRole::Follower(FlightWaiter { rx: rx.clone() });
        }
        let (tx, rx) = watch::channel(None);
        map.insert(key.clone(), rx);
        FlightRole::Leader(LeaderGuard {
            key,
            in_flight: Arc::clone(&self.in_flight),
            tx: Some(tx),
        })
    }
}

/// RAII guard owned by the single-flight leader.
///
/// Calling [`LeaderGuard::finish`] removes the key from the active map and broadcasts the outcome
/// to all followers. If the guard is dropped without calling `finish` (for example because the
/// leader's HTTP request was cancelled before blocking work started, or because the worker
/// panicked), `Drop` cleans up the map entry and broadcasts `Aborted` so followers never hang.
pub(crate) struct LeaderGuard<K, V, E>
where
    K: Eq + Hash + Clone,
{
    key: K,
    in_flight: FlightMap<K, V, E>,
    tx: Option<watch::Sender<Option<FlightOutcome<V, E>>>>,
}

impl<K, V, E> LeaderGuard<K, V, E>
where
    K: Eq + Hash + Clone,
{
    pub(crate) fn finish(mut self, result: Result<V, E>) {
        // Remove the key BEFORE notifying followers so any brand-new caller arriving right after
        // completion reads the newly populated cache instead of joining a finished flight.
        {
            let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&self.key);
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(FlightOutcome::Ready(result)));
        }
    }
}

impl<K, V, E> Drop for LeaderGuard<K, V, E>
where
    K: Eq + Hash + Clone,
{
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            {
                let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&self.key);
            }
            let _ = tx.send(Some(FlightOutcome::Aborted));
        }
    }
}

/// Handle held by a single-flight follower awaiting the leader's result.
pub(crate) struct FlightWaiter<V, E> {
    rx: watch::Receiver<Option<FlightOutcome<V, E>>>,
}

impl<V: Clone, E: Clone> FlightWaiter<V, E> {
    pub(crate) async fn wait(mut self) -> FlightWaitOutcome<V, E> {
        match self.rx.wait_for(|v| v.is_some()).await {
            Ok(guard) => match guard.as_ref() {
                Some(FlightOutcome::Ready(res)) => FlightWaitOutcome::Ready(res.clone()),
                Some(FlightOutcome::Aborted) | None => FlightWaitOutcome::Aborted,
            },
            Err(_) => FlightWaitOutcome::Aborted,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// DiskRenderCache — bounded, atomic disk-backed cache for NON-PROTECTED PDF/SVG/PSD renders
// ---------------------------------------------------------------------------------------------

/// Default total byte budget for `<data_dir>/render_cache/` (256 MiB).
pub(crate) const DISK_RENDER_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Default maximum cached render files under `<data_dir>/render_cache/`.
pub(crate) const DISK_RENDER_CACHE_MAX_FILES: usize = 4096;
/// Maximum size of a single rendered artifact accepted into the disk cache (16 MiB).
const DISK_RENDER_CACHE_MAX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
/// Minimum age of a cached file's `mtime` before a read hit reopens the file to touch it (10 min).
/// Avoids a write-open + metadata flush on every hot cache hit while preserving coarse LRU order.
pub(crate) const DISK_RENDER_CACHE_MTIME_COOLDOWN: Duration = Duration::from_secs(10 * 60);

const DISK_MAGIC: &[u8; 4] = b"PHRC";
const DISK_VERSION: u8 = 1;
const DISK_HEADER_LEN: usize = 8;

/// Computes the 80% low-watermark hysteresis target for eviction (`ceil(cap * 4 / 5)`).
const fn low_watermark_u64(cap: u64) -> u64 {
    let target = cap.saturating_mul(4).div_ceil(5);
    if target > cap { cap } else { target }
}

const fn low_watermark_usize(cap: usize) -> usize {
    let target = cap.saturating_mul(4).div_ceil(5);
    if target > cap { cap } else { target }
}

fn mime_to_tag(mime: &'static str) -> Option<u8> {
    match mime {
        "image/webp" => Some(1),
        "image/jpeg" => Some(2),
        "image/png" => Some(3),
        _ => None,
    }
}

fn tag_to_mime(tag: u8) -> Option<&'static str> {
    match tag {
        1 => Some("image/webp"),
        2 => Some("image/jpeg"),
        3 => Some("image/png"),
        _ => None,
    }
}

#[derive(Default)]
struct DiskUsageTracker {
    bytes: Option<u64>,
    files: Option<usize>,
}

/// Bounded, atomic, sharded disk cache for non-protected PDF/SVG/PSD rendered thumbnails under
/// `<data_dir>/render_cache/`.
///
/// Entries are keyed by BLAKE3 digest of `(kind | canonical_path | versioned_etag | params)`,
/// written atomically via sibling temp file + rename, and evicted least-recently-used first
/// (tracked via throttled `mtime` touches on read) using watermark hysteresis (~80% low watermark)
/// whenever total bytes or file count exceeds budget.
pub(crate) struct DiskRenderCache {
    root: PathBuf,
    max_bytes: u64,
    max_files: usize,
    low_bytes: u64,
    low_files: usize,
    mtime_cooldown: Duration,
    write_lock: Mutex<DiskUsageTracker>,
    #[cfg(test)]
    sweep_count: AtomicU64,
    #[cfg(test)]
    touch_count: AtomicU64,
}

impl DiskRenderCache {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_limits(
            root,
            DISK_RENDER_CACHE_MAX_BYTES,
            DISK_RENDER_CACHE_MAX_FILES,
        )
    }

    pub(crate) fn with_limits(root: impl Into<PathBuf>, max_bytes: u64, max_files: usize) -> Self {
        Self {
            root: root.into(),
            max_bytes,
            max_files,
            low_bytes: low_watermark_u64(max_bytes),
            low_files: low_watermark_usize(max_files),
            mtime_cooldown: DISK_RENDER_CACHE_MTIME_COOLDOWN,
            write_lock: Mutex::new(DiskUsageTracker::default()),
            #[cfg(test)]
            sweep_count: AtomicU64::new(0),
            #[cfg(test)]
            touch_count: AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_mtime_cooldown(mut self, cooldown: Duration) -> Self {
        self.mtime_cooldown = cooldown;
        self
    }

    #[cfg(test)]
    pub(crate) fn sweep_count(&self) -> u64 {
        self.sweep_count.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn touch_count(&self) -> u64 {
        self.touch_count.load(Ordering::Acquire)
    }

    fn entry_path(&self, cache_key: &str) -> PathBuf {
        let hex = blake3::hash(cache_key.as_bytes()).to_hex();
        let hex_str = hex.as_str();
        self.root.join(&hex_str[..2]).join(format!("{hex_str}.rc"))
    }

    /// Rejects symlinks anywhere along `<root>`, `<root>/<shard>`, or `<root>/<shard>/<key>.rc`
    /// so an attacker-controlled symlink can never read or overwrite files outside `render_cache`.
    fn require_plain_entry(&self, path: &Path) -> bool {
        if phoenix_db::layout::require_plain(&self.root).is_err() {
            return false;
        }
        if let Some(parent) = path.parent()
            && phoenix_db::layout::require_plain(parent).is_err()
        {
            return false;
        }
        phoenix_db::layout::require_plain(path).is_ok()
    }

    /// Reads a cached render from disk if present and valid, throttling `mtime` touches so hot
    /// hits do not reopen the file for writing on every read. Corrupt or truncated files are
    /// treated as a miss and best-effort removed.
    pub(crate) fn get(&self, cache_key: &str) -> Option<CachedRender> {
        if self.max_bytes == 0 || self.max_files == 0 {
            return None;
        }
        let path = self.entry_path(cache_key);
        if !self.require_plain_entry(&path) {
            return None;
        }
        let mut file = fs::File::open(&path).ok()?;
        let meta = file.metadata().ok();
        let initial_cap = meta
            .as_ref()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0)
            .min(DISK_RENDER_CACHE_MAX_ENTRY_BYTES as usize);
        let mut raw = Vec::with_capacity(initial_cap);
        file.read_to_end(&mut raw).ok()?;
        drop(file);

        if raw.len() <= DISK_HEADER_LEN
            || &raw[0..4] != DISK_MAGIC
            || raw[4] != DISK_VERSION
            || raw[6] != 0
            || raw[7] != 0
        {
            self.remove_corrupt_entry(&path, raw.len() as u64);
            return None;
        }
        let Some(mime) = tag_to_mime(raw[5]) else {
            self.remove_corrupt_entry(&path, raw.len() as u64);
            return None;
        };

        let should_touch = self.mtime_cooldown.is_zero()
            || meta
                .and_then(|m| m.modified().ok())
                .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                .is_some_and(|age| age >= self.mtime_cooldown);
        if should_touch && self.require_plain_entry(&path) {
            #[cfg(test)]
            self.touch_count.fetch_add(1, Ordering::AcqRel);
            touch_modified(&path);
        }

        let payload: Arc<[u8]> = Arc::from(&raw[DISK_HEADER_LEN..]);
        Some(CachedRender {
            mime,
            bytes: payload,
        })
    }

    fn remove_corrupt_entry(&self, path: &Path, byte_len: u64) {
        if fs::remove_file(path).is_ok()
            && let Ok(mut tracker) = self.write_lock.try_lock()
        {
            if let Some(cur) = tracker.bytes.as_mut() {
                *cur = cur.saturating_sub(byte_len);
            }
            if let Some(cur) = tracker.files.as_mut() {
                *cur = cur.saturating_sub(1);
            }
        }
    }

    /// Atomically persists a non-protected render to disk and enforces byte/file budgets.
    ///
    /// Failures are logged at debug level and ignored so disk cache I/O issues never break media
    /// responses.
    pub(crate) fn put(&self, cache_key: &str, value: &CachedRender) {
        if self.max_bytes == 0 || self.max_files == 0 || value.bytes.is_empty() {
            return;
        }
        let Some(tag) = mime_to_tag(value.mime) else {
            return;
        };
        let encoded_len = (DISK_HEADER_LEN + value.bytes.len()) as u64;
        if encoded_len > self.max_bytes || encoded_len > DISK_RENDER_CACHE_MAX_ENTRY_BYTES {
            return;
        }

        let mut frame = Vec::with_capacity(DISK_HEADER_LEN + value.bytes.len());
        frame.extend_from_slice(DISK_MAGIC);
        frame.push(DISK_VERSION);
        frame.push(tag);
        frame.extend_from_slice(&[0u8, 0u8]);
        frame.extend_from_slice(&value.bytes);

        let path = self.entry_path(cache_key);
        let mut tracker = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.require_plain_entry(&path) {
            return;
        }
        let prev_meta = fs::metadata(&path).ok();
        let prev_len = prev_meta.as_ref().map_or(0, |m| m.len());
        let existed = prev_meta.is_some();

        if let Err(err) = atomic_fs::write(&path, &frame, WriteOptions::CACHE.create_parent()) {
            tracing::debug!(%err, path = %path.display(), "disk render cache write failed");
            return;
        }

        let next_bytes = tracker
            .bytes
            .map(|cur| cur.saturating_sub(prev_len).saturating_add(encoded_len));
        let next_files = tracker
            .files
            .map(|cur| if existed { cur } else { cur.saturating_add(1) });

        let needs_sweep = next_bytes.is_none_or(|b| b > self.max_bytes)
            || next_files.is_none_or(|f| f > self.max_files);
        if needs_sweep {
            let (total_bytes, total_files) = self.enforce_budget(&path);
            tracker.bytes = Some(total_bytes);
            tracker.files = Some(total_files);
        } else {
            tracker.bytes = next_bytes;
            tracker.files = next_files;
        }
    }

    fn enforce_budget(&self, keep_path: &Path) -> (u64, usize) {
        #[cfg(test)]
        self.sweep_count.fetch_add(1, Ordering::AcqRel);

        let mut total_bytes = 0u64;
        let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        collect_cache_files(&self.root, &mut total_bytes, &mut entries);
        let mut total_files = entries.len();
        if total_bytes <= self.max_bytes && total_files <= self.max_files {
            return (total_bytes, total_files);
        }
        // Watermark hysteresis: once capacity is crossed, evict oldest entries down to the
        // ~80% low watermarks so subsequent misses do not trigger a full 256-shard sweep on
        // every single insert.
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        for (_, len, path) in entries {
            if total_bytes <= self.low_bytes && total_files <= self.low_files {
                break;
            }
            if path == keep_path {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
                total_files = total_files.saturating_sub(1);
            }
        }
        (total_bytes, total_files)
    }
}

fn collect_cache_files(
    dir: &Path,
    total_bytes: &mut u64,
    entries: &mut Vec<(SystemTime, u64, PathBuf)>,
) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let stale_tmp_cutoff = SystemTime::now().checked_sub(Duration::from_secs(600));
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_cache_files(&path, total_bytes, entries);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let is_rc = path.extension().and_then(|e| e.to_str()) == Some("rc");
        if !is_rc {
            // Opportunistically reap abandoned atomic temp files older than 10 minutes.
            if let (Some(cutoff), Ok(mtime)) = (stale_tmp_cutoff, meta.modified())
                && mtime < cutoff
            {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        *total_bytes = total_bytes.saturating_add(len);
        entries.push((mtime, len, path));
    }
}

fn touch_modified(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn byte_lru_evicts_in_lru_order_and_respects_byte_and_entry_limits() {
        let mut cache: ByteLruCache<String, CachedRender> = ByteLruCache::with_limits(3, 250);
        let mk = |len: usize, fill: u8| CachedRender {
            mime: "image/webp",
            bytes: Arc::from(vec![fill; len]),
        };

        // Insert a, b -> total 200 bytes.
        let a = mk(100, 1);
        let a_ptr = Arc::clone(&a.bytes);
        assert!(cache.insert("a".into(), a));
        assert!(cache.insert("b".into(), mk(100, 2)));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 200);

        // `peek` does NOT change recency; `get` promotes "a" to MRU so "b" becomes LRU.
        assert!(cache.peek("b").is_some());
        let hit_a = cache.get("a").expect("a hit");
        assert!(Arc::ptr_eq(&hit_a.bytes, &a_ptr));

        // Inserting c (100 bytes) exceeds 250 -> evicts LRU ("b"), keeping "a" and "c".
        assert!(cache.insert("c".into(), mk(100, 3)));
        assert!(cache.get("b").is_none());
        assert!(cache.peek("a").is_some());
        assert!(cache.peek("c").is_some());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 200);

        // Oversized single entry is skipped without evicting existing entries.
        assert!(!cache.insert("huge".into(), mk(251, 9)));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 200);
        assert!(cache.peek("a").is_some());
        assert!(cache.peek("c").is_some());

        // Replacing an existing entry adjusts byte accounting accurately (shrink & grow).
        assert!(cache.insert("a".into(), mk(40, 4)));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 140);
        assert!(cache.insert("a".into(), mk(150, 5)));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 250);

        // Replacing an existing key with an oversized entry removes the stale entry.
        assert!(!cache.insert("a".into(), mk(300, 6)));
        assert!(cache.peek("a").is_none());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 100);

        // Entry count limit (3) evicts LRU even within byte budget.
        assert!(cache.insert("d".into(), mk(10, 7)));
        assert!(cache.insert("e".into(), mk(10, 8)));
        assert_eq!(cache.len(), 3); // order: c (LRU), d, e (MRU)
        assert!(cache.get("c").is_some()); // order: d (LRU), e, c (MRU)
        assert!(cache.insert("f".into(), mk(10, 9)));
        assert_eq!(cache.len(), 3);
        assert!(cache.peek("d").is_none(), "d evicted by entry cap");
        assert_eq!(cache.total_bytes(), 120);

        // Remove, retain, and clear update accounting cleanly.
        assert!(cache.remove("e").is_some());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 110);

        cache.retain(|k, _| k != "f");
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 100);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn byte_lru_zero_capacity_never_stores() {
        let mut zero_entries: ByteLruCache<String, Arc<[u8]>> = ByteLruCache::with_limits(0, 1024);
        assert!(!zero_entries.insert("a".into(), Arc::from(vec![1u8; 4])));
        assert!(zero_entries.is_empty());

        let mut zero_bytes: ByteLruCache<String, Arc<[u8]>> = ByteLruCache::with_limits(4, 0);
        assert!(!zero_bytes.insert("a".into(), Arc::from(vec![1u8; 1])));
        assert!(zero_bytes.is_empty());
        // Zero-byte entries still fit under max_bytes = 0 when max_entries > 0.
        assert!(zero_bytes.insert("empty".into(), Arc::from(Vec::<u8>::new())));
        assert_eq!(zero_bytes.len(), 1);
    }

    #[tokio::test]
    async fn single_flight_coalesces_concurrent_requests_and_propagates_errors() {
        let sf: Arc<SingleFlight<String, Arc<[u8]>, String>> = Arc::new(SingleFlight::new());
        let executions = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Notify::new());

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let sf = Arc::clone(&sf);
            let executions = Arc::clone(&executions);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                match sf.begin("same-key".to_string()) {
                    FlightRole::Leader(guard) => {
                        executions.fetch_add(1, Ordering::SeqCst);
                        barrier.notified().await;
                        let payload: Arc<[u8]> = Arc::from(b"rendered-once".as_slice());
                        guard.finish(Ok(Arc::clone(&payload)));
                        Ok(payload)
                    }
                    FlightRole::Follower(waiter) => match waiter.wait().await {
                        FlightWaitOutcome::Ready(res) => res,
                        FlightWaitOutcome::Aborted => Err("unexpected abort".to_string()),
                    },
                }
            }));
        }

        // Let followers register while the leader is parked on `barrier`.
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(sf.in_flight_count(), 1);
        barrier.notify_waiters();

        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.expect("join").expect("ok payload"));
        }
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        assert_eq!(sf.in_flight_count(), 0);
        for res in &results {
            assert_eq!(res.as_ref(), b"rendered-once");
            assert!(Arc::ptr_eq(res, &results[0]));
        }

        // Error propagation: leader fails -> follower receives the same error, slot is cleaned up.
        let sf_err: Arc<SingleFlight<String, Arc<[u8]>, String>> = Arc::new(SingleFlight::new());
        let leader = match sf_err.begin("bad-key".to_string()) {
            FlightRole::Leader(g) => g,
            FlightRole::Follower(_) => panic!("expected leader"),
        };
        let follower = match sf_err.begin("bad-key".to_string()) {
            FlightRole::Follower(w) => w,
            FlightRole::Leader(_) => panic!("expected follower"),
        };
        leader.finish(Err("corrupt psd".to_string()));
        match follower.wait().await {
            FlightWaitOutcome::Ready(Err(msg)) => assert_eq!(msg, "corrupt psd"),
            other => panic!("expected error propagation, got {other:?}"),
        }
        assert_eq!(sf_err.in_flight_count(), 0);
    }

    #[tokio::test]
    async fn single_flight_leader_drop_aborts_cleanly_so_followers_never_hang() {
        let sf: SingleFlight<String, u32, String> = SingleFlight::new();
        let leader = match sf.begin("cancel-me".to_string()) {
            FlightRole::Leader(g) => g,
            FlightRole::Follower(_) => panic!("expected leader"),
        };
        let follower = match sf.begin("cancel-me".to_string()) {
            FlightRole::Follower(w) => w,
            FlightRole::Leader(_) => panic!("expected follower"),
        };
        assert_eq!(sf.in_flight_count(), 1);
        drop(leader);
        assert_eq!(sf.in_flight_count(), 0);
        assert!(matches!(follower.wait().await, FlightWaitOutcome::Aborted));

        // After abort, the follower can immediately claim leadership and finish.
        let new_leader = match sf.begin("cancel-me".to_string()) {
            FlightRole::Leader(g) => g,
            FlightRole::Follower(_) => panic!("expected new leader after abort"),
        };
        new_leader.finish(Ok(42));
        assert_eq!(sf.in_flight_count(), 0);
    }

    #[test]
    fn disk_render_cache_roundtrips_persists_across_restarts_and_enforces_budgets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("render_cache");

        // Header is 8 bytes; budget 220 bytes + max 2 files.
        let cache = DiskRenderCache::with_limits(&root, 220, 2);
        let mk = |mime: &'static str, len: usize, fill: u8| CachedRender {
            mime,
            bytes: Arc::from(vec![fill; len]),
        };

        cache.put("k1", &mk("image/webp", 80, 1));
        std::thread::sleep(Duration::from_millis(15));
        cache.put("k2", &mk("image/jpeg", 80, 2));

        // Fresh DiskRenderCache instance at the same root simulates a daemon restart.
        // Use a short mtime cooldown here so the 15ms LRU touch check below exercises promotion.
        let restarted = DiskRenderCache::with_limits(&root, 220, 2)
            .with_mtime_cooldown(Duration::from_millis(5));
        let hit1 = restarted.get("k1").expect("k1 persisted across restart");
        assert_eq!(hit1.mime, "image/webp");
        assert_eq!(hit1.bytes.as_ref(), &[1u8; 80]);
        let hit2 = restarted.get("k2").expect("k2 persisted across restart");
        assert_eq!(hit2.mime, "image/jpeg");
        assert_eq!(hit2.bytes.as_ref(), &[2u8; 80]);

        // Oversized entry (> max_bytes) is skipped without evicting existing entries.
        restarted.put("oversized", &mk("image/png", 250, 9));
        assert!(restarted.get("oversized").is_none());
        assert!(restarted.get("k1").is_some());
        assert!(restarted.get("k2").is_some());

        // Touch k1 so k2 is older, then insert k3 -> evicts k2 to satisfy max_files = 2 & max_bytes.
        std::thread::sleep(Duration::from_millis(15));
        assert!(restarted.get("k1").is_some());
        std::thread::sleep(Duration::from_millis(15));
        restarted.put("k3", &mk("image/png", 80, 3));
        assert!(restarted.get("k3").is_some());
        assert!(restarted.get("k1").is_some());
        assert!(restarted.get("k2").is_none(), "oldest entry k2 evicted");

        // Corrupt/truncated file is treated as a miss and cleaned up.
        let corrupt_path = restarted.entry_path("corrupt");
        fs::create_dir_all(corrupt_path.parent().unwrap()).expect("shard dir");
        fs::write(&corrupt_path, b"BAD!").expect("write corrupt");
        assert!(restarted.get("corrupt").is_none());
        assert!(!corrupt_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn disk_render_cache_refuses_symlinks_on_root_shard_and_entry() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let payload = CachedRender {
            mime: "image/webp",
            bytes: Arc::from(b"cached-bytes".as_slice()),
        };

        // 1. Symlinked cache root: put/get must refuse without writing outside.
        let sym_root = dir.path().join("sym_root");
        symlink(outside.path(), &sym_root).expect("symlink root");
        let cache_root = DiskRenderCache::with_limits(&sym_root, 1024 * 1024, 64);
        cache_root.put("root-key", &payload);
        assert!(cache_root.get("root-key").is_none());
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());

        // 2. Symlinked shard directory: put/get must refuse without writing outside.
        let plain_root = dir.path().join("plain_root");
        fs::create_dir_all(&plain_root).expect("plain root");
        let cache = DiskRenderCache::with_limits(&plain_root, 1024 * 1024, 64);
        let shard_entry = cache.entry_path("shard-key");
        let shard_dir = shard_entry.parent().unwrap();
        let outside_shard = outside.path().join("shard_target");
        fs::create_dir_all(&outside_shard).expect("outside shard");
        symlink(&outside_shard, shard_dir).expect("symlink shard dir");
        cache.put("shard-key", &payload);
        assert!(cache.get("shard-key").is_none());
        assert!(fs::read_dir(&outside_shard).unwrap().next().is_none());

        // 3. Symlinked entry file: put/get must refuse without reading or overwriting target.
        let entry_root = dir.path().join("entry_root");
        fs::create_dir_all(&entry_root).expect("entry root");
        let entry_cache = DiskRenderCache::with_limits(&entry_root, 1024 * 1024, 64);
        let entry_path = entry_cache.entry_path("entry-key");
        fs::create_dir_all(entry_path.parent().unwrap()).expect("entry shard");
        let target_file = outside.path().join("target.rc");
        let mut valid_frame = Vec::new();
        valid_frame.extend_from_slice(DISK_MAGIC);
        valid_frame.push(DISK_VERSION);
        valid_frame.push(1);
        valid_frame.extend_from_slice(&[0, 0]);
        valid_frame.extend_from_slice(b"secret-outside");
        fs::write(&target_file, &valid_frame).expect("write outside target");
        symlink(&target_file, &entry_path).expect("symlink entry");
        assert!(entry_cache.get("entry-key").is_none());
        entry_cache.put("entry-key", &payload);
        assert_eq!(fs::read(&target_file).unwrap(), valid_frame);
    }

    #[test]
    fn disk_render_cache_handles_unwritable_root_gracefully() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Using a regular file as the cache root makes creating shard subdirectories fail on
        // every OS (including when running as root), verifying graceful degradation.
        let blocker = dir.path().join("not_a_directory");
        fs::write(&blocker, b"blocker").expect("write blocker file");
        let cache = DiskRenderCache::with_limits(&blocker, 1024 * 1024, 64);
        let payload = CachedRender {
            mime: "image/jpeg",
            bytes: Arc::from(b"jpeg-data".as_slice()),
        };
        cache.put("unwritable-key", &payload);
        assert!(cache.get("unwritable-key").is_none());
        assert_eq!(fs::read(&blocker).unwrap(), b"blocker");
    }

    #[test]
    fn disk_render_cache_hysteresis_evicts_to_low_watermark_and_avoids_thrashing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("render_cache_hysteresis");

        // Cap: 10 files (low watermark = 8 files), ample byte cap.
        let cache = DiskRenderCache::with_limits(&root, 1024 * 1024, 10);
        let mk = |fill: u8| CachedRender {
            mime: "image/webp",
            bytes: Arc::from(vec![fill; 32]),
        };

        // Insert 10 files with strictly increasing deterministic mtimes (oldest = f0 .. newest = f9).
        let base = SystemTime::now() - Duration::from_secs(3600);
        for i in 0u8..10 {
            let key = format!("f{i}");
            cache.put(&key, &mk(i));
            let path = cache.entry_path(&key);
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open");
            file.set_modified(base + Duration::from_secs(u64::from(i) * 10))
                .expect("set mtime");
        }
        // Only the first `put` calibrated disk usage; puts 2..=10 walked ZERO shards.
        assert_eq!(cache.sweep_count(), 1);

        // 11th insert crosses max_files=10 -> single sweep evicts 3 oldest (f0, f1, f2) down to
        // low watermark (8 files remaining: f3..=f10).
        cache.put("f10", &mk(10));
        assert_eq!(cache.sweep_count(), 2);
        for i in 0..3 {
            assert!(
                cache.get(&format!("f{i}")).is_none(),
                "oldest entry f{i} should be evicted down to low watermark"
            );
        }
        for i in 3..=10 {
            assert!(
                cache.get(&format!("f{i}")).is_some(),
                "newer entry f{i} should remain after hysteresis eviction"
            );
        }

        // Next 2 inserts bring file count from 8 -> 9 -> 10 with ZERO additional shard sweeps!
        cache.put("f11", &mk(11));
        cache.put("f12", &mk(12));
        assert_eq!(
            cache.sweep_count(),
            2,
            "inserts below cap after hysteresis eviction must not sweep shards"
        );

        // Byte-cap hysteresis: max_bytes = 1000 (low = 800), max_files = 100.
        // Each 92-byte payload + 8-byte header = 100 bytes on disk.
        let byte_root = dir.path().join("render_cache_bytes");
        let byte_cache = DiskRenderCache::with_limits(&byte_root, 1000, 100);
        let mk100 = |fill: u8| CachedRender {
            mime: "image/webp",
            bytes: Arc::from(vec![fill; 92]),
        };
        for i in 0u8..10 {
            let key = format!("b{i}");
            byte_cache.put(&key, &mk100(i));
            let path = byte_cache.entry_path(&key);
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open");
            file.set_modified(base + Duration::from_secs(u64::from(i) * 10))
                .expect("set mtime");
        }
        assert_eq!(byte_cache.sweep_count(), 1);
        // 11th insert = 1100 bytes (> 1000) -> evicts 3 oldest down to 800 bytes (low watermark).
        byte_cache.put("b10", &mk100(10));
        assert_eq!(byte_cache.sweep_count(), 2);
        // Next 2 inserts bring bytes from 800 -> 900 -> 1000 with ZERO additional sweeps.
        byte_cache.put("b11", &mk100(11));
        byte_cache.put("b12", &mk100(12));
        assert_eq!(byte_cache.sweep_count(), 2);
    }

    #[test]
    fn disk_render_cache_throttles_mtime_touches_on_hot_hits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("render_cache_mtime");
        // Production default cooldown (10 minutes).
        let cache = DiskRenderCache::with_limits(&root, 1024 * 1024, 64);
        let payload = CachedRender {
            mime: "image/webp",
            bytes: Arc::from(b"hot-payload".as_slice()),
        };

        cache.put("hot", &payload);
        let path = cache.entry_path("hot");
        let initial_mtime = fs::metadata(&path)
            .expect("meta")
            .modified()
            .expect("mtime");

        // Repeated hot hits within the cooldown window must NOT reopen/touch the file.
        for _ in 0..8 {
            let hit = cache.get("hot").expect("hot hit");
            assert_eq!(hit.bytes.as_ref(), b"hot-payload");
        }
        assert_eq!(cache.touch_count(), 0);
        assert_eq!(
            fs::metadata(&path)
                .expect("meta")
                .modified()
                .expect("mtime"),
            initial_mtime
        );

        // Age the entry beyond DISK_RENDER_CACHE_MTIME_COOLDOWN: next hit touches mtime once.
        let stale_mtime =
            SystemTime::now() - DISK_RENDER_CACHE_MTIME_COOLDOWN - Duration::from_secs(60);
        {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open");
            file.set_modified(stale_mtime).expect("backdate mtime");
        }
        assert!(cache.get("hot").is_some());
        assert_eq!(cache.touch_count(), 1);
        let refreshed_mtime = fs::metadata(&path)
            .expect("meta")
            .modified()
            .expect("mtime");
        assert!(
            refreshed_mtime > stale_mtime + Duration::from_secs(30),
            "stale entry mtime should refresh once past cooldown"
        );

        // Immediate follow-up hits are throttled again.
        for _ in 0..5 {
            assert!(cache.get("hot").is_some());
        }
        assert_eq!(cache.touch_count(), 1);
    }
}
