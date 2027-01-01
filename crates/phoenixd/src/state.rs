//! Shared daemon state holding the SQLite writer, a WAL read-only connection pool, the in-memory
//! `LibraryIndex`, and a bounded query-handle cache.
//!
//! Every mutation follows the same lock order — `db` -> `index` -> `queries` — so the SQLite
//! writer serializes all change-sets and publication work while the index is only published after
//! the DB write is durable. Read-only RPCs and index scans run on the WAL reader pool without
//! blocking writers, and CPU-heavy index sorting runs after any DB lock is released.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::render_cache::{
    ByteLruCache, CachedRender, DiskRenderCache, RenderFailure, SingleFlight,
};
use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ContentRating, FolderId, Item, ItemId, MediaKind,
    PhoenixError, Result, Tag, TagAssignment, TagGroupId, TagId, clamp_rating, now_ms,
};
use phoenix_db::PhoenixDb;
use phoenix_db::folders::FolderRepository;
use phoenix_db::items::{ItemRepository, ItemSummaryRow, write_adopted_eagle_items};
use phoenix_db::op_log::OpLogRepository;
use phoenix_db::tags::TagRepository;
use phoenix_eagle::parser::{parse_item_metadata_bytes, to_phoenix_item};
use phoenix_eagle::root_meta::{
    FlattenedEagleRoot, flatten_root_metadata, parse_root_metadata_file,
};
use phoenix_eagle::{AdoptProgress, EagleScanner};
use phoenix_index::{IndexedItemRef, LibraryIndex, LibraryIndexBuilder, QuerySnapshot};
use phoenix_media::thumb_store::{ShardedThumbStore, ThumbnailStore};
use phoenix_protocol::{
    ItemSummary, LibraryStats, QueryHandle, RpcRequest, RpcResponse, ThumbBatchFrame,
    ThumbFrameEntry, ThumbRequest, ThumbTier, WindowRequest, WindowResponse,
};
use roaring::RoaringBitmap;
use rusqlite::OptionalExtension;

/// Caps resident `QuerySnapshot` entries so unclosed handles cannot exhaust RAM.
pub const MAX_CACHED_QUERIES: usize = 32;

/// Items per `upsert_items_batch` transaction during Eagle adopt.
const ADOPT_BATCH_SIZE: usize = 10_000;

/// Longest edge of a `T1Grid` thumbnail payload.
const T1_MAX_EDGE: u32 = 256;

/// Longest edge of a `T2Preview` thumbnail payload.
const T2_MAX_EDGE: u32 = 1024;

const THUMBHASH_MIME: &str = "application/vnd.phoenix.thumbhash";
const WEBP_MIME: &str = "image/webp";

/// Bounded LRU cache of immutable query snapshots keyed by `QueryHandle`.
#[derive(Debug)]
pub struct QueryCache {
    inner: ByteLruCache<QueryHandle, QuerySnapshot>,
}

impl Default for QueryCache {
    fn default() -> Self {
        Self {
            inner: ByteLruCache::with_max_entries(MAX_CACHED_QUERIES),
        }
    }
}

impl QueryCache {
    pub fn insert(&mut self, handle: QueryHandle, snapshot: QuerySnapshot) {
        self.inner.insert_sized(handle, snapshot, 0);
    }

    /// Looks a handle up and marks it most recently used.
    pub fn get(&mut self, handle: QueryHandle) -> Option<&QuerySnapshot> {
        self.inner.get_ref(&handle)
    }

    pub fn remove(&mut self, handle: QueryHandle) -> bool {
        self.inner.remove(&handle).is_some()
    }

    pub fn clear(&mut self) {
        self.inner.clear();
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

/// Maximum number of queued desktop control commands before rejecting new callers.
const MAX_PENDING_DESKTOP_COMMANDS: usize = 64;

/// Typed failure from [`DesktopControlBridge::enqueue_and_wait_typed`], allowing MCP callers to
/// distinguish a disconnected Desktop (eligible for headless daemon fallback) from timeouts,
/// queue-full, or disconnected waiters on a live Desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopBridgeError {
    /// No Suzaku Desktop instance has polled recently.
    NotConnected(String),
    /// Desktop was connected, but timed out, disconnected mid-flight, or the queue was full.
    Failed(String),
}

impl DesktopBridgeError {
    pub fn into_message(self) -> String {
        match self {
            Self::NotConnected(msg) | Self::Failed(msg) => msg,
        }
    }
}

/// Bidirectional loopback command queue connecting the always-on `phoenixd` MCP server to a
/// running Suzaku Desktop instance (`/api/desktop/poll`, `/api/desktop/result`, `/api/desktop/command`).
pub struct DesktopControlBridge {
    inner: Mutex<DesktopBridgeInner>,
    next_id: AtomicU64,
    notify: tokio::sync::Notify,
    tray_notify: tokio::sync::Notify,
}

#[derive(Default)]
struct DesktopBridgeInner {
    pending: VecDeque<(String, serde_json::Value)>,
    waiters: HashMap<String, mpsc::Sender<serde_json::Value>>,
    last_poll_at: Option<Instant>,
    /// Whether the connected Suzaku Desktop instance currently owns a visible native tray icon.
    /// Defaults to `true` for older desktop builds that do not send `?tray=0|1`.
    desktop_owns_tray: bool,
    /// Monotonic generation bumped on every explicit `disconnect_desktop()` call so an in-flight
    /// long-poll that was already parked before disconnect cannot resurrect Desktop liveness.
    disconnect_gen: u64,
    /// Monotonic sequence bumped on every new poll arrival so an older in-flight long-poll
    /// completing later cannot overwrite a newer `?tray=0|1` reading.
    poll_seq: u64,
}

impl Default for DesktopControlBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopControlBridge {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(DesktopBridgeInner::default()),
            next_id: AtomicU64::new(1),
            notify: tokio::sync::Notify::new(),
            tray_notify: tokio::sync::Notify::new(),
        }
    }

    /// True if a Suzaku Desktop process has polled the bridge within the last 10 seconds.
    pub fn is_desktop_connected(&self) -> bool {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.last_poll_at)
            .is_some_and(|at| at.elapsed() < Duration::from_secs(10))
    }

    /// True if a connected Suzaku Desktop process currently owns a visible system tray icon.
    pub fn desktop_owns_tray(&self) -> bool {
        self.inner.lock().ok().is_some_and(|g| {
            g.desktop_owns_tray
                && g.last_poll_at
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(10))
        })
    }

    /// Marks the desktop bridge as disconnected immediately (called when Suzaku Desktop quits
    /// cleanly so the daemon can take over the system tray icon without waiting for poll expiry).
    /// Also fails any in-flight command waiters and wakes parked long-polls so they exit without
    /// resurrecting `last_poll_at` or `desktop_owns_tray`.
    pub fn disconnect_desktop(&self) {
        let changed = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let was_tray = guard.desktop_owns_tray
                && guard
                    .last_poll_at
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(10));
            guard.disconnect_gen = guard.disconnect_gen.wrapping_add(1);
            guard.last_poll_at = None;
            guard.desktop_owns_tray = false;
            guard.pending.clear();
            // Dropping all senders wakes blocked `enqueue_and_wait` callers immediately.
            guard.waiters.clear();
            was_tray
        };
        // Wake parked long-polls so they observe the bumped `disconnect_gen` and bail out.
        self.notify.notify_waiters();
        if changed {
            self.tray_notify.notify_waiters();
        }
    }

    /// Returns a `Notified` future for Desktop tray ownership changes. Callers should pin and
    /// `.enable()` this *before* reading [`Self::desktop_owns_tray`] so no transition is missed.
    pub fn tray_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.tray_notify.notified()
    }

    /// Queues one `AppAction` JSON command for the desktop app and blocks until the desktop posts
    /// its result or `timeout` elapses. Fails fast if no desktop instance has polled recently.
    pub fn enqueue_and_wait(
        &self,
        action: serde_json::Value,
        timeout: Duration,
    ) -> std::result::Result<serde_json::Value, String> {
        self.enqueue_and_wait_typed(action, timeout)
            .map_err(DesktopBridgeError::into_message)
    }

    /// Typed variant of [`Self::enqueue_and_wait`] that distinguishes [`DesktopBridgeError::NotConnected`]
    /// from timeouts, queue-full, or mid-flight disconnection.
    pub fn enqueue_and_wait_typed(
        &self,
        action: serde_json::Value,
        timeout: Duration,
    ) -> std::result::Result<serde_json::Value, DesktopBridgeError> {
        let id = format!("cmd-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel();
        {
            let mut guard = self.inner.lock().map_err(|_| {
                DesktopBridgeError::Failed("desktop control bridge lock poisoned".to_string())
            })?;
            let connected = guard
                .last_poll_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(10));
            if !connected {
                return Err(DesktopBridgeError::NotConnected(
                    "Suzaku Desktop is not currently running or connected to suzakud. \
                     Headless library MCP tools (suzaku_stats, suzaku_search, suzaku_query, \
                     suzaku_list_folders, suzaku_list_tags, suzaku_get_item, suzaku_get_app_state, \
                     suzaku_mutate_items, suzaku_settings, suzaku_propose_change_set, \
                     suzaku_apply_change_set, suzaku_undo_change_set, and library management tools) \
                     still work without the desktop UI open."
                        .to_string(),
                ));
            }
            if guard.pending.len() >= MAX_PENDING_DESKTOP_COMMANDS {
                return Err(DesktopBridgeError::Failed(format!(
                    "desktop control queue is full ({MAX_PENDING_DESKTOP_COMMANDS} pending commands)"
                )));
            }
            guard.pending.push_back((id.clone(), action));
            guard.waiters.insert(id.clone(), tx);
        }
        self.notify.notify_waiters();
        match rx.recv_timeout(timeout) {
            Ok(result) => Ok(result),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut guard) = self.inner.lock() {
                    guard.waiters.remove(&id);
                    guard.pending.retain(|(queued_id, _)| queued_id != &id);
                }
                Err(DesktopBridgeError::Failed(
                    "Suzaku Desktop timed out while executing the command".to_string(),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(DesktopBridgeError::Failed(
                "Suzaku Desktop disconnected before completing the command".to_string(),
            )),
        }
    }

    /// Drains any pending commands immediately and records that Suzaku Desktop is alive.
    pub fn drain_pending(&self) -> Vec<(String, serde_json::Value)> {
        self.drain_pending_with_tray(None)
    }

    /// Drains any pending commands immediately, recording Desktop liveness and whether Desktop
    /// currently owns a visible system tray icon (`None` defaults to `true` for older clients).
    pub fn drain_pending_with_tray(
        &self,
        owns_tray: Option<bool>,
    ) -> Vec<(String, serde_json::Value)> {
        self.enter_poll(owns_tray).0
    }

    /// Records a new Desktop poll arrival, returning `(immediate_commands, disconnect_gen, poll_seq)`.
    fn enter_poll(&self, owns_tray: Option<bool>) -> (Vec<(String, serde_json::Value)>, u64, u64) {
        let (items, tray_changed, gen_id, seq) = {
            let Ok(mut guard) = self.inner.lock() else {
                return (Vec::new(), 0, 0);
            };
            let prev_connected = guard
                .last_poll_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(10));
            let prev_owns = prev_connected && guard.desktop_owns_tray;
            let next_owns = owns_tray.unwrap_or(true);
            guard.poll_seq = guard.poll_seq.wrapping_add(1);
            guard.last_poll_at = Some(Instant::now());
            guard.desktop_owns_tray = next_owns;
            (
                guard.pending.drain(..).collect(),
                prev_owns != next_owns,
                guard.disconnect_gen,
                guard.poll_seq,
            )
        };
        if tray_changed {
            self.tray_notify.notify_waiters();
        }
        (items, gen_id, seq)
    }

    /// Post-wait drain for [`Self::poll_commands_with_tray`]. Bails out without touching
    /// `last_poll_at` or `desktop_owns_tray` if Desktop disconnected while parked, and never lets
    /// an older poll overwrite a newer poll's `desktop_owns_tray`.
    fn finish_poll(
        &self,
        gen_at_entry: u64,
        seq_at_entry: u64,
    ) -> Vec<(String, serde_json::Value)> {
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        if guard.disconnect_gen != gen_at_entry {
            return Vec::new();
        }
        // Only refresh the heartbeat if no newer poll superseded us, and never re-stamp a stale
        // `desktop_owns_tray` value from the start of the wait.
        if guard.poll_seq == seq_at_entry {
            guard.last_poll_at = Some(Instant::now());
        }
        guard.pending.drain(..).collect()
    }

    /// Long-polls up to `wait` for pending desktop commands, returning immediately if any exist.
    /// Registers the `Notify` waiter BEFORE draining so no command enqueued in between can lose
    /// its wakeup.
    pub async fn poll_commands(&self, wait: Duration) -> Vec<(String, serde_json::Value)> {
        self.poll_commands_with_tray(wait, None).await
    }

    /// Long-polls up to `wait` for pending desktop commands while updating Desktop tray ownership.
    pub async fn poll_commands_with_tray(
        &self,
        wait: Duration,
        owns_tray: Option<bool>,
    ) -> Vec<(String, serde_json::Value)> {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let (immediate, gen_at_entry, seq_at_entry) = self.enter_poll(owns_tray);
        if !immediate.is_empty() {
            return immediate;
        }
        let _ = tokio::time::timeout(wait, notified).await;
        self.finish_poll(gen_at_entry, seq_at_entry)
    }

    /// Delivers a command result posted by Suzaku Desktop to its waiting caller.
    pub fn complete(&self, id: &str, result: serde_json::Value) -> bool {
        let waiter = self
            .inner
            .lock()
            .ok()
            .and_then(|mut guard| guard.waiters.remove(id));
        if let Some(tx) = waiter {
            let _ = tx.send(result);
            true
        } else {
            false
        }
    }
}

/// Maximum lock-free WAL-reader attempts for index rebuilds and text-query pairing before falling
/// back to one serialized pass under the writer mutex so heavy write load always converges.
const MAX_LOCK_FREE_ATTEMPTS: usize = 3;

/// Upper bound on eager `ColumnStore` pre-allocation derived from `MAX(id) + 1`, so a malformed
/// sparse id cannot trigger a runaway allocation before streaming starts.
const MAX_INDEX_PREALLOC_CAPACITY: usize = 16_000_000;

/// Maximum number of `(evicted_at_ms, eagle_id)` vault eviction entries kept in memory before
/// advancing `floor_ms` (which asks stale incremental clients with `checkTombstones=1` for a full resync).
const MAX_VAULT_EVICTION_ENTRIES: usize = 50_000;

/// Tracks genuine public→protected transitions so `/api/sync/delta` emits `deletedIds` ONLY for
/// items that were previously public and later became protected — never for pre-existing vault
/// items or brand-new items created directly inside a locked folder.
#[derive(Default)]
pub(crate) struct VaultEvictionTracker {
    initialized: bool,
    observed_public: RoaringBitmap,
    max_scanned_id: u32,
    last_revision: Option<(u64, u64, u64)>,
    entries: Vec<(i64, String)>,
    floor_ms: i64,
    last_eviction_ms: i64,
}

impl VaultEvictionTracker {
    fn push_evictions(&mut self, items: impl IntoIterator<Item = (u32, i64, String)>) {
        let batch_floor = self
            .last_eviction_ms
            .saturating_add(1)
            .max(self.floor_ms.saturating_add(1));
        let mut batch_max = self.last_eviction_ms;
        for (id, evicted_at_ms, eagle_id) in items {
            let ts = evicted_at_ms.max(batch_floor);
            batch_max = batch_max.max(ts);
            self.observed_public.remove(id);
            self.entries.push((ts, eagle_id));
        }
        self.last_eviction_ms = self.last_eviction_ms.max(batch_max);
        if self.entries.len() > MAX_VAULT_EVICTION_ENTRIES {
            self.entries
                .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let drop_count = self.entries.len() - MAX_VAULT_EVICTION_ENTRIES;
            if let Some((dropped_ts, _)) = self.entries.get(drop_count - 1) {
                self.floor_ms = self.floor_ms.max(*dropped_ts);
            }
            self.entries.drain(..drop_count);
        }
    }
}

/// Single-statement scalar library stats query (one WAL snapshot, one pass over `items`).
const LIBRARY_STATS_SQL: &str = "SELECT
        (SELECT COUNT(*) FROM folders),
        (SELECT COUNT(*) FROM tags),
        (SELECT COUNT(*) FROM ai_jobs WHERE status = 'pending'),
        COUNT(*),
        COALESCE(SUM(size_bytes), 0)
    FROM items
    WHERE trashed_at_ms IS NULL";

const INDEX_FOLDERS_SQL: &str = "SELECT id, parent_id FROM folders";
const INDEX_TAGS_SQL: &str = "SELECT id, parent_id FROM tags";

const INDEX_ITEMS_SQL: &str = "SELECT id, name, ext, kind, size_bytes, width, height,
        created_at_ms, modified_at_ms, rating, content_rating,
        favourite, seen, trashed_at_ms IS NOT NULL
    FROM items
    ORDER BY id";

const INDEX_ITEM_FOLDERS_SQL: &str =
    "SELECT folder_id, item_id FROM item_folders ORDER BY folder_id";

const INDEX_ITEM_TAGS_SQL: &str =
    "SELECT tag_id, suggested, item_id FROM item_tags ORDER BY tag_id, suggested, item_id";

const INDEX_ITEM_PALETTES_SQL: &str =
    "SELECT item_id, ratio, oklab_bin FROM item_palettes ORDER BY item_id, rank";

/// Read-only SQLite connections per file-backed library. Each keeps a 16 MiB page cache
/// (`cache_size=-16384`), so the pool stays small: enough for a burst of grid thumbnail
/// lookups to proceed in parallel without one slow reader blocking the rest.
pub(crate) const READER_CONNECTIONS: usize = 4;

#[derive(Clone)]
pub struct DaemonState {
    pub db: Arc<Mutex<PhoenixDb>>,
    /// Read-only WAL connections serving concurrent RPC reads, HTTP browsing, and index scans
    /// without blocking the single SQLite writer.
    readers: Arc<Vec<Mutex<PhoenixDb>>>,
    /// Round-robin start slot for [`DaemonState::read_db`], so concurrent readers (a phone grid
    /// fires 20–40 thumbnail requests at once) spread over the pool instead of piling onto one.
    next_reader: Arc<AtomicUsize>,
    /// Canonicalized uploads/library roots, reused across thumbnail and original requests.
    pub(crate) media_roots: Arc<crate::api::MediaRoots>,
    pub index: Arc<RwLock<LibraryIndex>>,
    pub queries: Arc<RwLock<QueryCache>>,
    pub next_handle: Arc<AtomicU64>,
    /// Monotonic index epoch — kept in lockstep with `LibraryIndex::epoch` on every mutation.
    pub epoch: Arc<AtomicU64>,
    /// Random per-boot identifier mixed into HTTP directory `ETag`s so validators never collide
    /// across daemon restarts or library swaps.
    boot_id: u64,
    /// Dedicated minimal read-only SQLite handle used solely for `PRAGMA data_version` checks on
    /// file-backed libraries (zero page cache, never contends with reader pool or writer mutex).
    version_conn: Option<Arc<Mutex<rusqlite::Connection>>>,
    /// Device identity recorded on every `op_log` entry this daemon writes.
    pub device_id: Arc<str>,
    /// Optional tiered thumbnail store backing `FetchThumbs` (`None` degrades to T0 only).
    pub thumbs: Option<Arc<ShardedThumbStore>>,
    /// `false` after [`DaemonState::open_lazy`] until the first index-backed request (or an
    /// explicit [`DaemonState::hydrate_index`]) has published the in-memory index.
    index_hydrated: Arc<AtomicBool>,
    /// Serializes on-demand hydration so only one full index build runs at a time.
    hydrate_gate: Arc<Mutex<()>>,
    /// Daemon data directory; `<data_dir>/uploads/` receives files uploaded from the phone. It
    /// never points into an adopted Eagle library.
    pub data_dir: Option<Arc<std::path::PathBuf>>,
    /// Path to the live SQLite database file (`None` for in-memory test databases).
    pub db_path: Option<Arc<std::path::PathBuf>>,
    /// The library's own data folder (`<library>/suzaku/`, see `phoenix_db::layout`):
    /// `uploads/` and `staging/` live here. Defaults to `data_dir`.
    pub library_dir: Option<Arc<std::path::PathBuf>>,
    /// The per-user `desktop_settings.json` holding Settings → MCP & Sync. MCP refuses every
    /// call when this is `None` or the file cannot be trusted (see `mcp::read_mcp_policy`).
    pub mcp_settings: Option<Arc<std::path::PathBuf>>,
    /// Assistant proposals awaiting `POST /api/changeset/apply`, keyed by change-set id.
    pub proposals: Arc<Mutex<crate::assistant::ProposalStore>>,
    /// Serializes read-modify-write updates to `<data_dir>/auto_filing_rules.json`.
    pub(crate) rules_lock: Arc<Mutex<()>>,
    /// Live loopback command queue allowing MCP / HTTP callers to drive Suzaku Desktop.
    pub desktop_bridge: Arc<DesktopControlBridge>,
    /// One memory-intensive render and one similarity search per library server.
    pub(crate) image_render: Arc<tokio::sync::Semaphore>,
    pub(crate) image_search: Arc<tokio::sync::Semaphore>,
    /// Bounded concurrency for external PDF rasterizer subprocesses.
    pub(crate) pdf_render: Arc<tokio::sync::Semaphore>,
    /// Bounded concurrency for on-demand SVG/SVGZ thumbnail rasterization.
    pub(crate) svg_render: Arc<tokio::sync::Semaphore>,
    /// Bounded in-memory LRU caches for PDF page count metadata, rendered PDF pages, and SVG
    /// thumbnails (unified on [`ByteLruCache`]).
    pub(crate) pdf_info_cache: Arc<Mutex<PdfInfoCache>>,
    pub(crate) pdf_page_cache: Arc<Mutex<PdfPageCache>>,
    pub(crate) svg_thumb_cache: Arc<Mutex<SvgThumbCache>>,
    /// Bounded concurrency and LRU cache for on-demand PSD thumbnail renders.
    pub(crate) psd_render: Arc<tokio::sync::Semaphore>,
    pub(crate) psd_thumb_cache: Arc<Mutex<PsdThumbCache>>,
    /// Bounded concurrency and LRU cache for on-demand font specimen thumbnail renders.
    pub(crate) font_render: Arc<tokio::sync::Semaphore>,
    pub(crate) font_thumb_cache: Arc<Mutex<FontThumbCache>>,
    /// Bounded concurrency and LRU cache for on-demand Camera RAW thumbnail renders.
    pub(crate) raw_render: Arc<tokio::sync::Semaphore>,
    pub(crate) raw_thumb_cache: Arc<Mutex<RawThumbCache>>,
    /// Bounded concurrency and LRU cache for on-demand 3D model preview thumbnail renders.
    pub(crate) model3d_render: Arc<tokio::sync::Semaphore>,
    pub(crate) model3d_thumb_cache: Arc<Mutex<Model3dThumbCache>>,
    /// Single-flight coalescers deduplicating concurrent identical non-protected render requests.
    pub(crate) pdf_page_flight: Arc<SingleFlight<String, CachedRender, RenderFailure>>,
    pub(crate) svg_thumb_flight: Arc<SingleFlight<String, CachedRender, RenderFailure>>,
    pub(crate) psd_thumb_flight: Arc<SingleFlight<String, CachedRender, RenderFailure>>,
    pub(crate) font_thumb_flight: Arc<SingleFlight<String, CachedRender, RenderFailure>>,
    pub(crate) raw_thumb_flight: Arc<SingleFlight<String, CachedRender, RenderFailure>>,
    pub(crate) model3d_thumb_flight: Arc<SingleFlight<String, CachedRender, RenderFailure>>,
    /// Bounded, atomic disk-backed cache under `<data_dir>/render_cache/` for non-protected
    /// PDF/SVG/PSD/font/RAW/3D rendered thumbnails. Password-protected items NEVER touch this
    /// cache.
    pub(crate) disk_render_cache: Option<Arc<DiskRenderCache>>,
    /// Bounded concurrency and strictly in-memory LRU cache for video frame capture / scrub
    /// previews (never persisted to disk; protected items bypass both the cache and single-flight
    /// coalescer completely).
    pub(crate) ffmpeg_frame: Arc<tokio::sync::Semaphore>,
    pub(crate) scrub_preview_cache: Arc<Mutex<ScrubPreviewCache>>,
    pub(crate) scrub_preview_flight:
        Arc<SingleFlight<String, Arc<[u8]>, crate::video_frame::ScrubFailure>>,
    /// Single-flight in-memory cache of serialized (and pre-compressed gzip) locked-view directory
    /// responses (`/api/library/info?mobile=1|0`, `/api/folder/list`) keyed by `(variant, epoch,
    /// db_rev, cfg_hash, read_only)`. Unlocked session views always bypass this shared cache.
    pub(crate) directory_cache: Arc<DirectoryCache>,
    pub(crate) similarity_cache: Arc<crate::similar::Cache>,
    /// Set while a set-based phone edit (or its undo) is between chunks; see `matching.rs`.
    pub(crate) batch_active: Arc<AtomicBool>,
    /// Set while a batch worker waits for another writer to release the library.
    pub(crate) batch_waiting: Arc<AtomicBool>,
    /// Where the Eagle-compatible capture routes may download from (public addresses only).
    pub(crate) capture_policy: crate::api::capture::CapturePolicy,
    /// Cached password-protected folder topology keyed by `(folder_rev, db_rev)`.
    pub(crate) folder_locks: Arc<RwLock<Option<FolderLockCacheEntry>>>,
    /// In-memory tracker of genuine public→protected item evictions for `/api/sync/delta`.
    pub(crate) vault_evictions: Arc<Mutex<VaultEvictionTracker>>,
    /// Monotonic revision bumped whenever `phoenixd` mutates the `folders` table (folder routes
    /// or Eagle adopt/re-adopt), avoiding full folder-table re-scans on non-folder item/tag writes.
    folder_rev: Arc<AtomicU64>,
    /// Serializes writes to `<data_dir>/boards.json`.
    pub(crate) board_write_lock: Arc<Mutex<()>>,
    /// Diagnostic counter of SQLite folder-lock scans performed by this daemon instance.
    #[cfg(test)]
    folder_lock_scans: Arc<AtomicU64>,
    /// Diagnostic counter of `PRAGMA data_version` queries executed by `lock_cache_revision`.
    #[cfg(test)]
    lock_data_version_queries: Arc<AtomicU64>,
    /// Monotonic base instant used to track per-session unlock idle expiry cheaply with atomics.
    boot_instant: Instant,
    /// Idle TTL in milliseconds for bearer-session folder unlocks (default 15 minutes).
    session_unlock_ttl_ms: Arc<AtomicU64>,
    /// Per-bearer-session unlocked password-protected root folder ids (`session_id -> UnlockedSession`).
    pub(crate) unlocked_sessions: Arc<RwLock<HashMap<u64, UnlockedSession>>>,
    /// Bounded concurrency for Argon2id password verifications on `/api/folder/unlock`.
    pub(crate) argon2_verify: Arc<tokio::sync::Semaphore>,
    /// Per-(session, folder) exponential backoff and global attempts/min rate limiter for
    /// `/api/folder/unlock`.
    pub(crate) unlock_limiter: Arc<Mutex<FolderUnlockLimiter>>,
    /// Serializes read-modify-write updates to `<data_dir>/plugin_sources.json`.
    pub(crate) plugin_store_lock: Arc<Mutex<()>>,
    /// Cached UTC day (`YYYY-MM-DD`) of the latest verified `PreAi` backup for this daemon run.
    pub(crate) pre_ai_backup_day: Arc<Mutex<Option<String>>>,
}

pub(crate) const PDF_RENDER_PERMITS: usize = 2;
pub(crate) const ARGON2_VERIFY_PERMITS: usize = 2;
pub(crate) const SESSION_UNLOCK_IDLE_TTL_MS: u64 = 15 * 60 * 1000;
pub(crate) const UNLOCK_BACKOFF_THRESHOLD: u32 = 5;
pub(crate) const UNLOCK_BACKOFF_BASE_SECS: u64 = 1;
pub(crate) const UNLOCK_BACKOFF_MAX_SECS: u64 = 60;
pub(crate) const UNLOCK_GLOBAL_MAX_PER_MIN: usize = 60;
const UNLOCK_GLOBAL_WINDOW: Duration = Duration::from_secs(60);
const UNLOCK_STATE_MAX_ENTRIES: usize = 1024;
const UNLOCK_STATE_STALE_AFTER: Duration = Duration::from_secs(15 * 60);

pub(crate) struct UnlockedSession {
    pub folders: HashMap<FolderId, phoenix_core::folder_lock::VerifierFingerprint>,
    /// Milliseconds since `DaemonState::boot_instant` when this session was last accessed.
    pub last_used_ms: AtomicU64,
}

#[derive(Debug, Clone)]
struct UnlockAttemptState {
    failures: u32,
    blocked_until: Option<Instant>,
    last_seen: Instant,
}

#[derive(Debug)]
pub(crate) struct FolderUnlockLimiter {
    per_target: HashMap<(u64, FolderId), UnlockAttemptState>,
    in_flight: HashSet<(u64, FolderId)>,
    global_attempts: VecDeque<Instant>,
    backoff_threshold: u32,
    backoff_base_secs: u64,
    backoff_max_secs: u64,
    global_max_per_min: usize,
}

impl Default for FolderUnlockLimiter {
    fn default() -> Self {
        Self {
            per_target: HashMap::new(),
            in_flight: HashSet::new(),
            global_attempts: VecDeque::new(),
            backoff_threshold: UNLOCK_BACKOFF_THRESHOLD,
            backoff_base_secs: UNLOCK_BACKOFF_BASE_SECS,
            backoff_max_secs: UNLOCK_BACKOFF_MAX_SECS,
            global_max_per_min: UNLOCK_GLOBAL_MAX_PER_MIN,
        }
    }
}

impl FolderUnlockLimiter {
    /// Enforces the global sliding-window attempts-per-minute cap (called BEFORE folder lookup so
    /// probing arbitrary folder IDs cannot bypass the global limit).
    pub(crate) fn check_global_allowed(
        &mut self,
        now: Instant,
    ) -> std::result::Result<(), Duration> {
        while let Some(&oldest) = self.global_attempts.front() {
            if now.saturating_duration_since(oldest) >= UNLOCK_GLOBAL_WINDOW {
                self.global_attempts.pop_front();
            } else {
                break;
            }
        }
        if self.global_attempts.len() >= self.global_max_per_min {
            let retry_after = self
                .global_attempts
                .front()
                .map(|&oldest| {
                    UNLOCK_GLOBAL_WINDOW
                        .saturating_sub(now.saturating_duration_since(oldest))
                        .max(Duration::from_secs(1))
                })
                .unwrap_or_else(|| Duration::from_secs(1));
            return Err(retry_after);
        }
        self.global_attempts.push_back(now);
        Ok(())
    }

    /// Checks per-`(session, folder)` backoff and acquires the single in-flight slot for this
    /// `(session_id, folder_id)` pair so a concurrent burst cannot bypass the failure backoff.
    pub(crate) fn try_begin_target(
        &mut self,
        session_id: u64,
        folder_id: FolderId,
        now: Instant,
    ) -> std::result::Result<(), Duration> {
        self.check_target_backoff(session_id, folder_id, now)?;
        if !self.in_flight.insert((session_id, folder_id)) {
            return Err(Duration::from_secs(1));
        }
        Ok(())
    }

    /// Re-checks per-`(session, folder)` backoff (for example after waiting on `argon2_verify`).
    pub(crate) fn check_target_backoff(
        &self,
        session_id: u64,
        folder_id: FolderId,
        now: Instant,
    ) -> std::result::Result<(), Duration> {
        if let Some(entry) = self.per_target.get(&(session_id, folder_id))
            && let Some(until) = entry.blocked_until
            && now < until
        {
            return Err(until.duration_since(now));
        }
        Ok(())
    }

    pub(crate) fn finish_target(&mut self, session_id: u64, folder_id: FolderId) {
        self.in_flight.remove(&(session_id, folder_id));
    }

    pub(crate) fn record_failure(&mut self, session_id: u64, folder_id: FolderId, now: Instant) {
        if self.per_target.len() >= UNLOCK_STATE_MAX_ENTRIES {
            self.per_target.retain(|_, v| {
                now.saturating_duration_since(v.last_seen) < UNLOCK_STATE_STALE_AFTER
            });
        }
        let entry = self
            .per_target
            .entry((session_id, folder_id))
            .or_insert_with(|| UnlockAttemptState {
                failures: 0,
                blocked_until: None,
                last_seen: now,
            });
        entry.failures = entry.failures.saturating_add(1);
        entry.last_seen = now;
        if entry.failures >= self.backoff_threshold {
            let exp = (entry.failures - self.backoff_threshold).min(10);
            let delay = self
                .backoff_base_secs
                .saturating_mul(1u64 << exp)
                .min(self.backoff_max_secs);
            entry.blocked_until = Some(now + Duration::from_secs(delay));
        }
    }

    pub(crate) fn record_success(&mut self, session_id: u64, folder_id: FolderId) {
        self.per_target.remove(&(session_id, folder_id));
    }

    #[cfg(test)]
    pub(crate) fn set_global_max_per_min(&mut self, max: usize) {
        self.global_max_per_min = max;
    }

    #[cfg(test)]
    pub(crate) fn is_in_flight(&self, session_id: u64, folder_id: FolderId) -> bool {
        self.in_flight.contains(&(session_id, folder_id))
    }
}
pub(crate) const PDF_INFO_CACHE_MAX_ENTRIES: usize = 256;
pub(crate) const PDF_PAGE_CACHE_MAX_ENTRIES: usize = 32;
pub(crate) const PDF_PAGE_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const SVG_RENDER_PERMITS: usize = 4;
pub(crate) const SVG_THUMB_CACHE_MAX_ENTRIES: usize = 64;
pub(crate) const SVG_THUMB_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const PSD_RENDER_PERMITS: usize = 2;
pub(crate) const PSD_THUMB_CACHE_MAX_ENTRIES: usize = 32;
pub(crate) const PSD_THUMB_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const FONT_RENDER_PERMITS: usize = 4;
pub(crate) const FONT_THUMB_CACHE_MAX_ENTRIES: usize = 64;
pub(crate) const FONT_THUMB_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const RAW_RENDER_PERMITS: usize = 2;
pub(crate) const RAW_THUMB_CACHE_MAX_ENTRIES: usize = 64;
pub(crate) const RAW_THUMB_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MODEL3D_RENDER_PERMITS: usize = 2;
pub(crate) const MODEL3D_THUMB_CACHE_MAX_ENTRIES: usize = 64;
pub(crate) const MODEL3D_THUMB_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const FFMPEG_FRAME_PERMITS: usize = 2;
pub(crate) const SCRUB_PREVIEW_CACHE_MAX_ENTRIES: usize = 512;
pub(crate) const SCRUB_PREVIEW_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

pub(crate) type PdfInfoCache = ByteLruCache<String, usize>;
#[cfg(test)]
pub(crate) type CachedPdfPage = CachedRender;
pub(crate) type PdfPageCache = ByteLruCache<String, CachedRender>;
pub(crate) type SvgThumbCache = ByteLruCache<String, CachedRender>;
pub(crate) type PsdThumbCache = ByteLruCache<String, CachedRender>;
pub(crate) type FontThumbCache = ByteLruCache<String, CachedRender>;
pub(crate) type RawThumbCache = ByteLruCache<String, CachedRender>;
pub(crate) type Model3dThumbCache = ByteLruCache<String, CachedRender>;
/// Strictly in-memory bounded LRU cache for video scrub preview JPEG frames.
/// Never persisted to disk so password-protected video frames never touch disk storage.
pub(crate) type ScrubPreviewCache = ByteLruCache<String, Arc<[u8]>>;

/// Minimum serialized directory JSON size (in bytes) worth pre-compressing with gzip in RAM.
/// Smaller payloads still compress dynamically via `http::json_compression_layer`.
pub(crate) const DIRECTORY_GZIP_MIN_BYTES: usize = 4096;

/// Bounded number of serialized locked-view directory payloads kept in RAM across variants.
const MAX_DIRECTORY_CACHE_ENTRIES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DirectoryCacheVariant {
    LibraryMobile,
    LibraryBasic,
    FolderList,
}

/// Cache key for strictly locked-view (`unlocked == empty`) directory snapshots.
/// Unlocked session responses bypass [`DirectoryCache`] entirely so unlocked vault metadata can
/// never be cached or leaked across sessions.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DirectoryCacheKey {
    pub variant: DirectoryCacheVariant,
    pub epoch: u64,
    pub db_rev: u64,
    pub cfg_hash: u64,
    pub read_only: bool,
}

#[derive(Clone)]
pub(crate) struct CachedDirectoryPayload {
    pub etag: String,
    pub json: axum::body::Bytes,
    /// Pre-compressed gzip representation when `json.len() >= DIRECTORY_GZIP_MIN_BYTES`.
    pub gzip: Option<axum::body::Bytes>,
}

type DirectoryInFlightResult =
    std::result::Result<CachedDirectoryPayload, (axum::http::StatusCode, String)>;

struct DirectoryInFlightSlot {
    state: Mutex<Option<DirectoryInFlightResult>>,
    condvar: std::sync::Condvar,
}

#[derive(Default)]
struct DirectoryCacheInner {
    entries: HashMap<DirectoryCacheKey, CachedDirectoryPayload>,
    order: VecDeque<DirectoryCacheKey>,
    in_flight: HashMap<DirectoryCacheKey, Arc<DirectoryInFlightSlot>>,
}

#[derive(Default)]
pub(crate) struct DirectoryCache {
    inner: Mutex<DirectoryCacheInner>,
    #[cfg(test)]
    builds: AtomicU64,
}

impl DirectoryCache {
    /// Returns a cached locked-view directory payload or coalesces concurrent cold builds for the
    /// same key into one single-flight execution.
    pub(crate) fn get_or_build<F>(
        &self,
        key: DirectoryCacheKey,
        build: F,
    ) -> std::result::Result<CachedDirectoryPayload, crate::api::ApiError>
    where
        F: FnOnce() -> std::result::Result<CachedDirectoryPayload, crate::api::ApiError>,
    {
        let (slot, is_leader) = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(hit) = inner.entries.get(&key) {
                return Ok(hit.clone());
            }
            if let Some(existing) = inner.in_flight.get(&key) {
                (Arc::clone(existing), false)
            } else {
                let slot = Arc::new(DirectoryInFlightSlot {
                    state: Mutex::new(None),
                    condvar: std::sync::Condvar::new(),
                });
                inner.in_flight.insert(key.clone(), Arc::clone(&slot));
                (slot, true)
            }
        };

        if !is_leader {
            let mut guard = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while guard.is_none() {
                guard = slot
                    .condvar
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            return match guard
                .as_ref()
                .expect("in-flight directory result populated")
            {
                Ok(payload) => Ok(payload.clone()),
                Err((status, msg)) => Err(crate::api::ApiError::new(*status, msg.clone())),
            };
        }

        // Ensures waiting callers always wake up even if `build()` panics.
        struct LeaderGuard<'a> {
            cache: &'a DirectoryCache,
            key: DirectoryCacheKey,
            slot: Arc<DirectoryInFlightSlot>,
            completed: bool,
        }
        impl Drop for LeaderGuard<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    {
                        let mut inner = self
                            .cache
                            .inner
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        inner.in_flight.remove(&self.key);
                    }
                    let mut state = self
                        .slot
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *state = Some(Err((
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "directory build aborted".to_string(),
                    )));
                    self.slot.condvar.notify_all();
                }
            }
        }

        let mut leader_guard = LeaderGuard {
            cache: self,
            key: key.clone(),
            slot: Arc::clone(&slot),
            completed: false,
        };

        #[cfg(test)]
        self.builds.fetch_add(1, Ordering::AcqRel);

        let result = build();
        let outcome: DirectoryInFlightResult = match &result {
            Ok(payload) => Ok(payload.clone()),
            Err(err) => Err((err.status, err.message.clone())),
        };

        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.in_flight.remove(&key);
            if let Ok(ref payload) = result {
                // Prune older revisions of the same variant immediately so stale snapshots do not
                // retain RAM after mutations or read-only toggles.
                let stale: Vec<DirectoryCacheKey> = inner
                    .entries
                    .keys()
                    .filter(|k| {
                        k.variant == key.variant
                            && (k.epoch != key.epoch
                                || k.db_rev != key.db_rev
                                || k.read_only != key.read_only)
                    })
                    .cloned()
                    .collect();
                for old_key in stale {
                    inner.entries.remove(&old_key);
                    inner.order.retain(|k| k != &old_key);
                }
                inner.order.retain(|k| k != &key);
                while inner.entries.len() >= MAX_DIRECTORY_CACHE_ENTRIES {
                    if let Some(evicted) = inner.order.pop_front() {
                        inner.entries.remove(&evicted);
                    } else {
                        break;
                    }
                }
                inner.order.push_back(key.clone());
                inner.entries.insert(key, payload.clone());
            }
        }

        {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *state = Some(outcome);
            slot.condvar.notify_all();
        }
        leader_guard.completed = true;
        result
    }

    #[cfg(test)]
    pub(crate) fn build_count(&self) -> u64 {
        self.builds.load(Ordering::Acquire)
    }
}

/// Cached Eagle password-lock topology.
#[derive(Clone, Debug, Default)]
pub(crate) struct FolderLockSnapshot {
    /// Folders that directly carry a non-empty Eagle `password` verifier.
    pub verifiers: HashMap<FolderId, String>,
    /// Constant-time-comparable verifier fingerprints for every directly protected folder.
    pub verifier_fingerprints: HashMap<FolderId, phoenix_core::folder_lock::VerifierFingerprint>,
    /// Set of folder IDs that directly carry a password verifier (`verifiers.keys()`).
    pub direct_protected: HashSet<FolderId>,
    /// Every password-protected folder and its descendants, mapped to the chain of protected
    /// ancestors ordered outermost-to-innermost.
    pub protected_chains: HashMap<FolderId, Vec<FolderId>>,
    /// Sorted ids of all password-protected folders and their descendants.
    pub all_protected_ids: Vec<FolderId>,
    /// Sorted external ids (`eagle_id`, or numeric string fallback) of `all_protected_ids`,
    /// matching the folder identifiers exposed in `/api/library/info` and `/api/sync/delta`.
    pub all_protected_external_ids: Vec<String>,
    /// Deterministic BLAKE3 digest of `all_protected_ids` only (protected folder topology),
    /// deliberately excluding password verifiers and temporary session unlocks so password
    /// rotation never forces mobile clients into a full catalog resync.
    pub lock_generation: String,
}

#[derive(Clone, Debug)]
pub(crate) struct FolderLockCacheEntry {
    pub folder_rev: u64,
    pub db_rev: u64,
    /// Writer-side marker used to advance `db_rev` across our own non-folder writes without
    /// rescanning `folders`: `PRAGMA data_version` on `self.db` for file-backed DBs, or
    /// `total_changes()` on `self.db` for in-memory DBs.
    pub writer_marker: Option<u64>,
    pub snapshot: Arc<FolderLockSnapshot>,
}

impl DaemonState {
    /// Opens (creating if needed) the SQLite database and hydrates the in-memory index.
    pub fn open(db_path: &Path) -> Result<Self> {
        let state = Self::open_lazy(db_path)?;
        state.hydrate_index()?;
        Ok(state)
    }

    /// Opens the SQLite database without building the in-memory index, so start-up stays instant
    /// on very large libraries. The index is built on the first index-backed request (see
    /// [`DaemonState::ensure_index_hydrated`]); DB-only paths such as the `/api/*` library
    /// API never pay for it.
    pub fn open_lazy(db_path: &Path) -> Result<Self> {
        let mut state = Self::from_db(PhoenixDb::open(db_path)?)?;
        state.db_path = Some(Arc::new(db_path.to_path_buf()));
        if db_path.is_file() {
            state.readers = Arc::new(
                (0..READER_CONNECTIONS)
                    .map(|_| PhoenixDb::open_reader(db_path).map(Mutex::new))
                    .collect::<Result<Vec<_>>>()?,
            );
            let conn = rusqlite::Connection::open_with_flags(
                db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|e| PhoenixError::Storage(format!("open version reader: {e}")))?;
            conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA cache_size=0;")
                .map_err(|e| PhoenixError::Storage(format!("configure version reader: {e}")))?;
            state.version_conn = Some(Arc::new(Mutex::new(conn)));
        }
        state.index_hydrated.store(false, Ordering::Release);
        Ok(state)
    }

    /// Opens an in-memory database and hydrates the (empty) index.
    pub fn open_in_memory() -> Result<Self> {
        let state = Self::from_db(PhoenixDb::open_in_memory()?)?;
        state.hydrate_index()?;
        Ok(state)
    }

    fn from_db(db: PhoenixDb) -> Result<Self> {
        // A replacement database at the same origin and filesystem path must not
        // inherit a phone's consent to receive camera-roll backups.
        db.conn()
            .execute(
                "INSERT OR IGNORE INTO schema_meta (key, value)
                 VALUES ('camera_backup_id', lower(hex(randomblob(16))))",
                [],
            )
            .map_err(|e| PhoenixError::Storage(format!("initialize backup identity: {e}")))?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            readers: Arc::default(),
            next_reader: Arc::default(),
            media_roots: Arc::default(),
            index: Arc::new(RwLock::new(LibraryIndex::default())),
            queries: Arc::new(RwLock::new(QueryCache::default())),
            next_handle: Arc::new(AtomicU64::new(1)),
            epoch: Arc::new(AtomicU64::new(1)),
            boot_id: new_boot_id(),
            version_conn: None,
            device_id: Arc::from("local"),
            thumbs: None,
            index_hydrated: Arc::new(AtomicBool::new(true)),
            hydrate_gate: Arc::new(Mutex::new(())),
            data_dir: None,
            db_path: None,
            library_dir: None,
            mcp_settings: None,
            proposals: Arc::new(Mutex::new(crate::assistant::ProposalStore::default())),
            rules_lock: Arc::new(Mutex::new(())),
            desktop_bridge: Arc::new(DesktopControlBridge::new()),
            image_render: Arc::new(tokio::sync::Semaphore::new(1)),
            image_search: Arc::new(tokio::sync::Semaphore::new(
                crate::similar::IMAGE_SEARCH_PERMITS,
            )),
            pdf_render: Arc::new(tokio::sync::Semaphore::new(PDF_RENDER_PERMITS)),
            svg_render: Arc::new(tokio::sync::Semaphore::new(SVG_RENDER_PERMITS)),
            pdf_info_cache: Arc::new(Mutex::new(PdfInfoCache::with_max_entries(
                PDF_INFO_CACHE_MAX_ENTRIES,
            ))),
            pdf_page_cache: Arc::new(Mutex::new(PdfPageCache::with_limits(
                PDF_PAGE_CACHE_MAX_ENTRIES,
                PDF_PAGE_CACHE_MAX_BYTES,
            ))),
            svg_thumb_cache: Arc::new(Mutex::new(SvgThumbCache::with_limits(
                SVG_THUMB_CACHE_MAX_ENTRIES,
                SVG_THUMB_CACHE_MAX_BYTES,
            ))),
            psd_render: Arc::new(tokio::sync::Semaphore::new(PSD_RENDER_PERMITS)),
            psd_thumb_cache: Arc::new(Mutex::new(PsdThumbCache::with_limits(
                PSD_THUMB_CACHE_MAX_ENTRIES,
                PSD_THUMB_CACHE_MAX_BYTES,
            ))),
            font_render: Arc::new(tokio::sync::Semaphore::new(FONT_RENDER_PERMITS)),
            font_thumb_cache: Arc::new(Mutex::new(FontThumbCache::with_limits(
                FONT_THUMB_CACHE_MAX_ENTRIES,
                FONT_THUMB_CACHE_MAX_BYTES,
            ))),
            raw_render: Arc::new(tokio::sync::Semaphore::new(RAW_RENDER_PERMITS)),
            raw_thumb_cache: Arc::new(Mutex::new(RawThumbCache::with_limits(
                RAW_THUMB_CACHE_MAX_ENTRIES,
                RAW_THUMB_CACHE_MAX_BYTES,
            ))),
            model3d_render: Arc::new(tokio::sync::Semaphore::new(MODEL3D_RENDER_PERMITS)),
            model3d_thumb_cache: Arc::new(Mutex::new(Model3dThumbCache::with_limits(
                MODEL3D_THUMB_CACHE_MAX_ENTRIES,
                MODEL3D_THUMB_CACHE_MAX_BYTES,
            ))),
            pdf_page_flight: Arc::new(SingleFlight::new()),
            svg_thumb_flight: Arc::new(SingleFlight::new()),
            psd_thumb_flight: Arc::new(SingleFlight::new()),
            font_thumb_flight: Arc::new(SingleFlight::new()),
            raw_thumb_flight: Arc::new(SingleFlight::new()),
            model3d_thumb_flight: Arc::new(SingleFlight::new()),
            disk_render_cache: None,
            ffmpeg_frame: Arc::new(tokio::sync::Semaphore::new(FFMPEG_FRAME_PERMITS)),
            scrub_preview_cache: Arc::new(Mutex::new(ScrubPreviewCache::with_limits(
                SCRUB_PREVIEW_CACHE_MAX_ENTRIES,
                SCRUB_PREVIEW_CACHE_MAX_BYTES,
            ))),
            scrub_preview_flight: Arc::new(SingleFlight::new()),
            directory_cache: Arc::default(),
            similarity_cache: Arc::default(),
            batch_active: Arc::default(),
            batch_waiting: Arc::default(),
            capture_policy: crate::api::capture::CapturePolicy::default(),
            folder_locks: Arc::default(),
            vault_evictions: Arc::default(),
            folder_rev: Arc::new(AtomicU64::new(1)),
            board_write_lock: Arc::new(Mutex::new(())),
            #[cfg(test)]
            folder_lock_scans: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            lock_data_version_queries: Arc::new(AtomicU64::new(0)),
            boot_instant: Instant::now(),
            session_unlock_ttl_ms: Arc::new(AtomicU64::new(SESSION_UNLOCK_IDLE_TTL_MS)),
            unlocked_sessions: Arc::default(),
            argon2_verify: Arc::new(tokio::sync::Semaphore::new(ARGON2_VERIFY_PERMITS)),
            unlock_limiter: Arc::default(),
            plugin_store_lock: Arc::new(Mutex::new(())),
            pre_ai_backup_day: Arc::new(Mutex::new(None)),
        })
    }

    /// Base per-user directory used to resolve default versioned backup paths
    /// (`<base>/backups/<library-slug>`). Uses the directory holding `desktop_settings.json`
    /// when configured (keeping tests hermetic), falling back to `data_dir`.
    pub fn backup_base_dir(&self) -> Option<std::path::PathBuf> {
        self.mcp_settings
            .as_deref()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .or_else(|| self.data_dir.as_deref().cloned())
    }

    /// Lets the capture routes download from loopback and private addresses, so tests can serve
    /// files from `127.0.0.1`.
    #[cfg(test)]
    pub(crate) fn allow_private_capture_targets(mut self) -> Self {
        self.capture_policy.allow_private_targets = true;
        self
    }

    /// Skips the capture routes' check of the first URL only, so a test served from
    /// `127.0.0.1` can show that redirects and DNS answers are still checked.
    #[cfg(test)]
    pub(crate) fn trust_first_capture_hop(mut self) -> Self {
        self.capture_policy.trust_first_hop = true;
        self
    }

    /// Lowers the capture routes' download limit, so tests can exceed it cheaply.
    #[cfg(test)]
    pub(crate) fn with_capture_limit(mut self, max_bytes: u64) -> Self {
        self.capture_policy.max_bytes = max_bytes;
        self
    }

    /// Sets the daemon data directory (per-user runtime files; also the uploads folder's parent
    /// unless [`Self::with_library_dir`] says otherwise) and enables the bounded disk render cache
    /// under `<data_dir>/render_cache/` for non-protected PDF/SVG/PSD renders.
    pub fn with_data_dir(mut self, data_dir: impl Into<std::path::PathBuf>) -> Self {
        let dir = data_dir.into();
        self.disk_render_cache = Some(Arc::new(DiskRenderCache::new(dir.join("render_cache"))));
        self.data_dir = Some(Arc::new(dir));
        self
    }

    /// Sets the library's data folder, the parent of `uploads/` and `staging/`.
    pub fn with_library_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.library_dir = Some(Arc::new(dir.into()));
        self
    }

    /// Sets the per-user `desktop_settings.json` that MCP reads its policy from.
    pub fn with_mcp_settings(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.mcp_settings = Some(Arc::new(path.into()));
        self
    }

    /// Where uploads and their staging live: the library's data folder, else the data directory.
    pub fn uploads_parent(&self) -> Option<&std::path::Path> {
        self.library_dir
            .as_deref()
            .or(self.data_dir.as_deref())
            .map(std::path::PathBuf::as_path)
    }

    /// Whether the in-memory index currently reflects the database.
    pub fn is_index_hydrated(&self) -> bool {
        self.index_hydrated.load(Ordering::Acquire)
    }

    /// Builds the index on first use after [`DaemonState::open_lazy`]. Concurrent callers wait on
    /// the same build instead of starting their own.
    pub fn ensure_index_hydrated(&self) -> Result<()> {
        if self.is_index_hydrated() {
            return Ok(());
        }
        let _gate = self
            .hydrate_gate
            .lock()
            .map_err(|_| PhoenixError::Storage("index hydration gate poisoned".into()))?;
        if self.is_index_hydrated() {
            return Ok(());
        }
        self.hydrate_index()?;
        Ok(())
    }

    /// Overrides the device identity stamped into `op_log` entries.
    pub fn with_device_id(mut self, device_id: impl Into<Arc<str>>) -> Self {
        self.device_id = device_id.into();
        self
    }

    /// Enables `T1`/`T2` thumbnail reads for `FetchThumbs`.
    pub fn with_thumb_store(mut self, store: Arc<ShardedThumbStore>) -> Self {
        self.thumbs = Some(store);
        self
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Loads the whole library from SQLite into a fresh `LibraryIndex`, advances both epochs to
    /// the same new value, and drops every cached query snapshot because their ids/orderings may
    /// no longer agree with the index. Returns the number of indexed items.
    ///
    /// Tag rows themselves are not indexed — the index keys tag bitmaps by the `TagId` carried on
    /// each item assignment — so `ListTags`/`ListTagGroups` read them straight from SQLite.
    pub fn hydrate_index(&self) -> Result<usize> {
        let (loaded, _epoch) = self.rebuild_index()?;
        self.write_queries().clear();
        Ok(loaded)
    }

    /// Marks the in-memory index stale after a write that bypassed the ChangeSet machinery
    /// (`/api/item/update`, `/api/item/upload`) without rebuilding it: the cached index is
    /// dropped and the next index-backed request rebuilds it lazily
    /// ([`DaemonState::ensure_index_hydrated`]). A single edit therefore never costs a full
    /// library scan, and a burst of edits costs at most one.
    ///
    /// The caller must hold the writer mutex (`db`) — the same `db` -> `index` order as every
    /// other publication — so a hydration that loaded rows before the write sees the epoch
    /// bump and retries instead of publishing a stale index.
    pub(crate) fn invalidate_index(&self, db: &PhoenixDb) {
        // Freeing a 1.5M-item index takes seconds: the old one is moved out under the lock and
        // dropped after it (and the writer mutex the caller holds is released by the caller).
        let retired = {
            let mut index = self.write_index();
            let retired = if self.is_index_hydrated() {
                self.index_hydrated.store(false, Ordering::Release);
                Some(std::mem::take(&mut *index))
            } else {
                None
            };
            index.epoch = self.bump_epoch();
            retired
        };
        self.write_queries().clear();
        self.note_non_folder_write(db, None);
        std::thread::spawn(move || drop(retired));
    }

    /// Brings the in-memory index in line with one item the HTTP API just rewrote (the caller
    /// holds the writer mutex and has committed). An index that is not built needs nothing
    /// beyond the epoch bump: it is built from the database when first used. Cached query
    /// handles stay valid, as after a change set: their `epoch` marks them stale.
    pub(crate) fn index_item_rewritten(
        &self,
        db: &PhoenixDb,
        item: &Item,
        previous_tags: Option<&[TagAssignment]>,
        changes_before: Option<u64>,
    ) {
        let mut index = self.write_index();
        let epoch = self.bump_epoch();
        if self.is_index_hydrated() {
            if let Some(previous) = previous_tags {
                index.update_metadata(item, previous);
            } else {
                index.upsert_item(item);
            }
        }
        index.epoch = epoch;
        drop(index);
        self.note_non_folder_write(db, changes_before);
    }

    /// [`Self::index_item_rewritten`] for a committed batch: one index lock and one epoch.
    /// `previous_tags` is set for items whose folders did not change (metadata patch).
    #[cfg(test)]
    pub(crate) fn index_items_rewritten(
        &self,
        db: &PhoenixDb,
        items: &[(&Item, Option<&[TagAssignment]>)],
    ) {
        let mut index = self.write_index();
        let epoch = self.bump_epoch();
        if self.is_index_hydrated() {
            index.rewrite_items(items);
        }
        index.epoch = epoch;
        drop(index);
        self.note_non_folder_write(db, None);
    }

    /// Applies sparse metadata/relation patches for a committed batch under one index lock and
    /// one epoch, without hydrating full [`Item`] rows. Falls back to `db.get_item` only for any
    /// item not yet present in the index.
    pub(crate) fn index_items_patched(
        &self,
        db: &PhoenixDb,
        patches: &[phoenix_index::ItemMetadataPatch<'_>],
    ) {
        let mut index = self.write_index();
        let epoch = self.bump_epoch();
        if self.is_index_hydrated() {
            let unknown = index.patch_metadata_batch(patches);
            for id in unknown {
                if let Ok(Some(item)) = db.get_item(id) {
                    index.upsert_item(&item);
                }
            }
        }
        index.epoch = epoch;
        drop(index);
        self.note_non_folder_write(db, None);
    }

    /// Publish a committed batch under a single index lock and epoch. The caller holds
    /// the database mutex. Repeated item ids are applied in the request's order.
    pub(crate) fn index_tags_edited(
        &self,
        db: &PhoenixDb,
        edits: &[(ItemId, Vec<TagId>, Vec<TagId>)],
        suggested: bool,
        modified: &[(ItemId, i64)],
        dropped: &[TagId],
    ) {
        let mut index = self.write_index();
        let epoch = self.bump_epoch();
        if self.is_index_hydrated() {
            let states = edits.iter().flat_map(|(id, add, remove)| {
                remove
                    .iter()
                    .map(move |&tag| (*id, tag, None))
                    .chain(add.iter().map(move |&tag| (*id, tag, Some(suggested))))
            });
            index.set_tag_states(states, dropped);
            index.update_modified(modified);
        }
        index.epoch = epoch;
        drop(index);
        self.note_non_folder_write(db, None);
    }

    /// Incrementally records newly created child tag links in the in-memory index without
    /// scanning the `tags` table or cloning bitmaps. The caller holds the database mutex.
    pub(crate) fn index_tag_links_created(&self, db: &PhoenixDb, links: &[(TagId, Option<TagId>)]) {
        let mut index = self.write_index();
        let epoch = self.bump_epoch();
        if self.is_index_hydrated() {
            index.insert_tag_links(links);
        }
        index.epoch = epoch;
        drop(index);
        self.note_non_folder_write(db, None);
    }

    /// Incrementally updates `by_tag_recursive` along changed ancestor chains after committed tag
    /// reparents (`POST /api/tag/parent`). The caller holds the database mutex.
    pub(crate) fn index_tags_reparented(&self, db: &PhoenixDb, changes: &[(TagId, Option<TagId>)]) {
        let mut index = self.write_index();
        let epoch = self.bump_epoch();
        if self.is_index_hydrated() {
            index.reparent_tags(changes);
        }
        index.epoch = epoch;
        drop(index);
        self.note_non_folder_write(db, None);
    }

    /// Rebuilds and publishes the index from the current DB rows, keeping both epochs equal.
    ///
    /// On file-backed WAL databases the five-table scan runs inside a single read-only WAL
    /// transaction on the reader pool (selecting only the columns `LibraryIndex` consumes and
    /// streaming directly into `ColumnStore` and `BitmapStore`), and the CPU-heavy sort runs
    /// without any lock. Publication briefly takes `db` -> `index` and verifies the epoch did not
    /// move; after [`MAX_LOCK_FREE_ATTEMPTS`] raced attempts (or on an in-memory database with no
    /// reader pool), one serialized pass under the writer mutex guarantees convergence.
    fn rebuild_index(&self) -> Result<(usize, u64)> {
        self.rebuild_index_inner(None)
    }

    fn rebuild_index_inner(
        &self,
        on_lock_free_scan: Option<&dyn Fn(usize)>,
    ) -> Result<(usize, u64)> {
        if !self.readers.is_empty() {
            for attempt in 0..MAX_LOCK_FREE_ATTEMPTS {
                let base_epoch = self.current_epoch();
                let (builder, folder_links, tag_links) = {
                    let db = self.read_db()?;
                    let hook = on_lock_free_scan.map(|cb| move || cb(attempt));
                    scan_library_for_index_with_hook(&db, hook.as_ref().map(|h| h as &dyn Fn()))?
                };
                if self.current_epoch() != base_epoch {
                    continue;
                }
                let loaded = builder.item_count();
                let mut built = builder.finish_with_tags(&folder_links, &tag_links);

                let published = {
                    let _db = self.lock_db()?;
                    let mut index = self.write_index();
                    if self.current_epoch() == base_epoch {
                        let epoch = self.bump_epoch();
                        built.epoch = epoch;
                        let retired = std::mem::replace(&mut *index, built);
                        // Mark hydrated while still holding `_db` so no SQLite write can slip
                        // between publishing the index and flipping the flag.
                        self.index_hydrated.store(true, Ordering::Release);
                        Ok((epoch, retired))
                    } else {
                        Err(built)
                    }
                };
                match published {
                    Ok((epoch, retired)) => {
                        drop(retired);
                        return Ok((loaded, epoch));
                    }
                    Err(stale) => {
                        drop(stale);
                    }
                }
            }
        }

        // Serialized fallback (in-memory DB or sustained write storm past the retry cap): hold the
        // writer across scan, sort, and publish so hydration is guaranteed to converge in one pass.
        let (loaded, epoch, retired) = {
            let db = self.lock_db()?;
            let (builder, folder_links, tag_links) = scan_library_for_index(&db)?;
            let loaded = builder.item_count();
            let mut built = builder.finish_with_tags(&folder_links, &tag_links);
            let mut index = self.write_index();
            let epoch = self.bump_epoch();
            built.epoch = epoch;
            let retired = std::mem::replace(&mut *index, built);
            self.index_hydrated.store(true, Ordering::Release);
            (loaded, epoch, retired)
        };
        drop(retired);
        Ok((loaded, epoch))
    }

    /// Adopts an Eagle library in place: scans `images/<ID>.info/`, parses every `metadata.json`
    /// plus the root folder/tag-group tree, upserts folders, tag groups, tags, and items, then
    /// hydrates the index. Per-item corruption is counted in `AdoptProgress::skipped_items`
    /// instead of aborting the adopt, and re-running it updates the existing rows.
    pub fn adopt_eagle_library(&self, library_root: &Path) -> Result<AdoptProgress> {
        if !EagleScanner::is_valid_library(library_root) {
            return Err(PhoenixError::NotFound(format!(
                "not an Eagle library (needs metadata.json and images/): {}",
                library_root.display()
            )));
        }

        let scanner = EagleScanner::new(library_root);
        let root = parse_root_metadata_file(&scanner.root_metadata_path())?;
        let flat = flatten_root_metadata(&root);
        let (scanned, mut progress) = scanner.scan_parallel(|_| {})?;

        let import_ts_ms = now_ms();
        let (folder_lookup, mut tags, group_lookup) = {
            let mut db = self.lock_db()?;
            let folder_lookup = upsert_eagle_folders(&mut db, &flat)?;
            self.bump_folder_rev();
            let group_lookup = upsert_eagle_tag_groups(&mut db, &flat)?;

            let mut tags = TagBook::load(&db)?;
            // `tag_to_group` is the only place the root metadata records group membership,
            // and its map order is random: sort names so dense tag ids stay deterministic.
            let mut grouped_tags: Vec<&String> = flat.tag_to_group.keys().collect();
            grouped_tags.sort();
            for name in grouped_tags {
                let group_id = tag_group_for(&flat, &group_lookup, name);
                tags.ensure(&mut db, name, group_id)?;
            }
            for folder in &flat.folders {
                for name in &folder.tags {
                    let group_id = tag_group_for(&flat, &group_lookup, name);
                    tags.ensure(&mut db, name, group_id)?;
                }
            }
            (folder_lookup, tags, group_lookup)
        };

        let parse_workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 4))
            .unwrap_or(4);
        for chunk in scanned.chunks(ADOPT_BATCH_SIZE) {
            let sub_len = chunk.len().div_ceil(parse_workers).max(1);
            let outcomes: Vec<Vec<Option<phoenix_eagle::EagleItemMetadata>>> =
                std::thread::scope(|scope| {
                    let handles: Vec<_> = chunk
                        .chunks(sub_len)
                        .map(|sub| {
                            scope.spawn(move || {
                                sub.iter()
                                    .map(|entry| {
                                        std::fs::read(&entry.metadata_path)
                                            .map_err(PhoenixError::from)
                                            .and_then(|bytes| parse_item_metadata_bytes(&bytes))
                                            .ok()
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_default())
                        .collect()
                });
            let mut parsed = Vec::with_capacity(chunk.len());
            for sub_out in outcomes {
                for maybe_meta in sub_out {
                    match maybe_meta {
                        Some(metadata) => parsed.push(metadata),
                        None => {
                            progress.skipped_items = progress.skipped_items.saturating_add(1);
                            progress.parsed_items = progress.parsed_items.saturating_sub(1);
                        }
                    }
                }
            }
            if parsed.is_empty() {
                continue;
            }

            let mut db = self.lock_db()?;
            for metadata in &parsed {
                for name in &metadata.tags {
                    let group_id = tag_group_for(&flat, &group_lookup, name);
                    tags.ensure(&mut db, name, group_id)?;
                }
            }
            // Resolve identity and merge local edits under the same write lock as desktop.
            write_adopted_eagle_items(
                &mut db,
                &parsed,
                |metadata| metadata.id.as_str(),
                |metadata| (metadata.last_modified(), metadata.is_deleted),
                |metadata, id| {
                    to_phoenix_item(metadata, id, &folder_lookup, &tags.ids, import_ts_ms)
                },
            )?;
        }

        self.hydrate_index()?;
        Ok(progress)
    }

    /// Executes one wire request. Failures are returned as [`RpcResponse::Error`] so the transport
    /// layer never has to translate `PhoenixError` itself.
    pub fn handle_rpc(&self, req: RpcRequest) -> RpcResponse {
        match self.try_handle_rpc(req) {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(code = error_code(&error), %error, "rpc request failed");
                RpcResponse::Error {
                    code: error_code(&error).into(),
                    message: error.to_string(),
                }
            }
        }
    }

    fn try_handle_rpc(&self, req: RpcRequest) -> Result<RpcResponse> {
        match req {
            RpcRequest::Ping => Ok(RpcResponse::Pong {
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            }),
            RpcRequest::GetStats => Ok(RpcResponse::Stats(self.stats()?)),
            RpcRequest::OpenQuery { query } => self.open_query(query),
            RpcRequest::CloseQuery { handle } => {
                self.write_queries().remove(handle);
                Ok(RpcResponse::QueryClosed)
            }
            RpcRequest::FetchWindow(request) => self.fetch_window(request),
            RpcRequest::FetchThumbs(request) => self.fetch_thumbs(request),
            RpcRequest::GetItem { id } => {
                let item = {
                    let db = self.read_db()?;
                    db.get_item(id)?
                };
                match item {
                    Some(item) => Ok(RpcResponse::Item(item)),
                    None => Err(PhoenixError::NotFound(format!("item {}", id.0))),
                }
            }
            RpcRequest::ListFolders => {
                let folders = {
                    let db = self.read_db()?;
                    db.list_folders()?
                };
                Ok(RpcResponse::Folders(folders))
            }
            RpcRequest::GetFolder { id } => {
                let folder = {
                    let db = self.read_db()?;
                    db.get_folder(id)?
                };
                match folder {
                    Some(folder) => Ok(RpcResponse::Folder(folder)),
                    None => Err(PhoenixError::NotFound(format!("folder {}", id.0))),
                }
            }
            RpcRequest::ListTags => {
                let tags = {
                    let db = self.read_db()?;
                    db.list_tags()?
                };
                Ok(RpcResponse::Tags(tags))
            }
            RpcRequest::ListTagGroups => {
                let groups = {
                    let db = self.read_db()?;
                    db.list_tag_groups()?
                };
                Ok(RpcResponse::TagGroups(groups))
            }
            // Neither needs a built index: with one, its ops are applied to it in place; without
            // one (the daemon after start-up) only SQLite changes and the index is built from the
            // database when a query first needs it.
            RpcRequest::ApplyChangeSet { change_set } => {
                self.refuse_read_only()?;
                self.apply_change_set(change_set)
            }
            RpcRequest::UndoChangeSet { id } => {
                self.refuse_read_only()?;
                self.undo_change_set(id)
            }
        }
    }

    pub(crate) fn stats_for_session(&self, session_id: Option<u64>) -> Result<LibraryStats> {
        let db = self.read_db()?;
        let locked_ids = self.locked_folder_ids_for(&db, session_id)?;
        if locked_ids.is_empty() {
            drop(db);
            return self.stats();
        }
        let mut items_sql = String::from(
            "SELECT COUNT(*), COALESCE(SUM(i.size_bytes), 0) FROM items i WHERE i.trashed_at_ms IS NULL",
        );
        let mut items_args = Vec::new();
        crate::api::append_excluded_folders_clause(
            &mut items_sql,
            &mut items_args,
            "i.id",
            &locked_ids,
        );
        let (total_items, total_bytes): (i64, i64) = db
            .conn()
            .query_row(&items_sql, rusqlite::params_from_iter(items_args), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(|e| {
                PhoenixError::Storage(format!("query filtered library item stats: {e}"))
            })?;

        let mut folders_sql = String::from("SELECT COUNT(*) FROM folders f WHERE 1 = 1");
        let mut folders_args = Vec::new();
        crate::api::append_excluded_folder_id_clause(
            &mut folders_sql,
            &mut folders_args,
            "f.id",
            &locked_ids,
        );
        let total_folders: i64 = db
            .conn()
            .query_row(
                &folders_sql,
                rusqlite::params_from_iter(folders_args),
                |row| row.get(0),
            )
            .map_err(|e| {
                PhoenixError::Storage(format!("query filtered library folder stats: {e}"))
            })?;

        let total_tags = crate::api::count_visible_tags(&db, &locked_ids)
            .map_err(|e| PhoenixError::Storage(e.message))?;

        let mut jobs_sql =
            String::from("SELECT COUNT(*) FROM ai_jobs j WHERE j.status = 'pending'");
        let mut jobs_args = Vec::new();
        crate::api::append_excluded_folders_clause(
            &mut jobs_sql,
            &mut jobs_args,
            "j.item_id",
            &locked_ids,
        );
        let pending_ai_jobs: i64 = db
            .conn()
            .query_row(&jobs_sql, rusqlite::params_from_iter(jobs_args), |row| {
                row.get(0)
            })
            .map_err(|e| PhoenixError::Storage(format!("query filtered ai jobs stats: {e}")))?;

        Ok(LibraryStats {
            epoch: self.current_epoch(),
            total_items: u64::try_from(total_items).unwrap_or(0),
            total_folders: u64::try_from(total_folders).unwrap_or(0),
            total_tags: u64::try_from(total_tags).unwrap_or(0),
            total_bytes: u64::try_from(total_bytes).unwrap_or(0),
            pending_ai_jobs: u64::try_from(pending_ai_jobs).unwrap_or(0),
        })
    }

    fn stats(&self) -> Result<LibraryStats> {
        let db = self.read_db()?;
        let (total_folders, total_tags, pending_ai_jobs, total_items, total_bytes): (
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = db
            .conn()
            .prepare_cached(LIBRARY_STATS_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare library stats: {e}")))?
            .query_row([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .map_err(|e| PhoenixError::Storage(format!("query library stats: {e}")))?;
        Ok(LibraryStats {
            epoch: self.current_epoch(),
            total_items: u64::try_from(total_items).unwrap_or(0),
            total_folders: u64::try_from(total_folders).unwrap_or(0),
            total_tags: u64::try_from(total_tags).unwrap_or(0),
            total_bytes: u64::try_from(total_bytes).unwrap_or(0),
            pending_ai_jobs: u64::try_from(pending_ai_jobs).unwrap_or(0),
        })
    }

    fn open_query(&self, query: phoenix_core::Query) -> Result<RpcResponse> {
        self.open_query_for_session(query, crate::api::current_session_id())
    }

    pub(crate) fn open_query_for_session(
        &self,
        query: phoenix_core::Query,
        session_id: Option<u64>,
    ) -> Result<RpcResponse> {
        let text = query
            .filter
            .text_query
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let excluded_folders = {
            let db = self.read_db()?;
            self.locked_folder_ids_for(&db, session_id)?
        };

        // Text hits live in SQLite and the remaining predicates in the index. On file-backed WAL
        // databases, run the SQLite text scan on the reader pool first (so writes are not blocked
        // during FTS5/LIKE scans), then briefly verify the epoch under `db` -> `index` (read)
        // before dropping `db` and executing the query. After `MAX_LOCK_FREE_ATTEMPTS` raced
        // attempts (or on an in-memory DB), fall back to reading text hits under `lock_db()` so
        // the query always converges at a consistent generation.
        // An API write can invalidate the index between hydration and the read below; the flag
        // is flipped under the index write lock, so seeing it still set while holding the read
        // lock proves the snapshot is built from a published index. Otherwise hydrate again.
        let mut lock_free_attempts = 0usize;
        let snapshot = loop {
            self.ensure_index_hydrated()?;
            let snapshot = match text {
                Some(text)
                    if !self.readers.is_empty() && lock_free_attempts < MAX_LOCK_FREE_ATTEMPTS =>
                {
                    let base_epoch = self.current_epoch();
                    let ids = {
                        let db = self.read_db()?;
                        text_hit_ids(&db, text, query.filter.include_trashed)?
                    };
                    let mut bitmap = RoaringBitmap::new();
                    for id in ids {
                        bitmap.insert(id.0);
                    }
                    let (index, valid) = {
                        let _db = self.lock_db()?;
                        let index = self.read_index();
                        let valid = self.is_index_hydrated() && self.current_epoch() == base_epoch;
                        (index, valid)
                    };
                    if valid {
                        Some(index.execute_query_excluding(
                            &query,
                            Some(&bitmap),
                            &excluded_folders,
                        ))
                    } else {
                        lock_free_attempts += 1;
                        None
                    }
                }
                Some(text) => {
                    let (bitmap, index, valid) = {
                        let db = self.lock_db()?;
                        let ids = text_hit_ids(&db, text, query.filter.include_trashed)?;
                        let mut bitmap = RoaringBitmap::new();
                        for id in ids {
                            bitmap.insert(id.0);
                        }
                        let index = self.read_index();
                        let valid = self.is_index_hydrated();
                        (bitmap, index, valid)
                    };
                    valid.then(|| {
                        index.execute_query_excluding(&query, Some(&bitmap), &excluded_folders)
                    })
                }
                None => {
                    let index = self.read_index();
                    self.is_index_hydrated()
                        .then(|| index.execute_query_excluding(&query, None, &excluded_folders))
                }
            };
            if let Some(snapshot) = snapshot {
                break snapshot?;
            }
        };

        let handle = QueryHandle(self.next_handle.fetch_add(1, Ordering::AcqRel));
        let epoch = snapshot.epoch();
        let total_count = snapshot.total_count();
        self.write_queries().insert(handle, snapshot);
        Ok(RpcResponse::QueryOpened {
            handle,
            epoch,
            total_count,
        })
    }

    fn fetch_window(&self, request: WindowRequest) -> Result<RpcResponse> {
        let snapshot = {
            let mut queries = self.write_queries();
            queries.get(request.handle).cloned().ok_or_else(|| {
                PhoenixError::NotFound(format!("query handle {}", request.handle.0))
            })?
        };
        let ids = snapshot.window(request.offset, request.limit);
        let items = if ids.is_empty() {
            Vec::new()
        } else {
            let db = self.read_db()?;
            db.get_item_summaries(&ids)?
                .into_iter()
                .map(summary_from_row)
                .collect()
        };
        Ok(RpcResponse::Window(WindowResponse {
            handle: request.handle,
            epoch: snapshot.epoch(),
            total_count: snapshot.total_count(),
            offset: request.offset,
            items,
        }))
    }

    fn fetch_thumbs(&self, request: ThumbRequest) -> Result<RpcResponse> {
        // Snapshot the dimensions (and any inline `T0` payload) on a WAL reader in one batched
        // query, then read the on-disk tiers without holding any DB connection.
        let candidates = if request.item_ids.is_empty() {
            Vec::new()
        } else {
            let include_thumbhash = matches!(request.tier, ThumbTier::T0ThumbHash);
            let rows = {
                let db = self.read_db()?;
                db.get_item_thumb_meta(&request.item_ids, include_thumbhash)?
            };
            rows.into_iter()
                .map(|meta| {
                    let (mime, dims) = match request.tier {
                        ThumbTier::T0ThumbHash => (THUMBHASH_MIME, (meta.width, meta.height)),
                        ThumbTier::T1Grid => {
                            (WEBP_MIME, scaled_dims(meta.width, meta.height, T1_MAX_EDGE))
                        }
                        ThumbTier::T2Preview => {
                            (WEBP_MIME, scaled_dims(meta.width, meta.height, T2_MAX_EDGE))
                        }
                    };
                    (meta.id, mime, dims, meta.thumbhash)
                })
                .collect()
        };

        let mut entries = Vec::with_capacity(candidates.len());
        for (id, mime, dims, inline) in candidates {
            let bytes = match inline {
                Some(bytes) => Some(bytes),
                None => self.read_thumb(id, request.tier),
            };
            if let Some(bytes) = bytes {
                entries.push(ThumbFrameEntry {
                    item_id: id,
                    mime: mime.into(),
                    width: dims.0,
                    height: dims.1,
                    bytes,
                });
            }
        }
        Ok(RpcResponse::Thumbs(ThumbBatchFrame {
            tier: request.tier,
            entries,
        }))
    }

    /// [`crate::api::require_writable`] for the RPC socket and writer-lock re-checks.
    fn refuse_read_only(&self) -> Result<()> {
        crate::api::require_writable(self).map_err(|e| PhoenixError::ReadOnly(e.message))
    }

    /// Verifies inside an active writer lock that no operation in `ops` targets an item or
    /// folder currently locked for `session_id`.
    pub(crate) fn ensure_change_ops_unlocked(
        &self,
        db: &PhoenixDb,
        session_id: Option<u64>,
        ops: &[ChangeOp],
    ) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let locked_folders = self.locked_folder_set_for(db, session_id)?;
        if locked_folders.is_empty() {
            return Ok(());
        }
        let mut item_ids = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                ChangeOp::AddToFolder { item_id, folder_id }
                | ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                    if locked_folders.contains(folder_id) {
                        return Err(PhoenixError::Unauthorized(
                            crate::api::FORBID_LOCKED_FOLDER.into(),
                        ));
                    }
                    item_ids.push(*item_id);
                }
                _ => item_ids.push(op.item_id()),
            }
        }
        if !self
            .locked_item_ids_among(db, session_id, &item_ids)?
            .is_empty()
        {
            return Err(PhoenixError::Unauthorized(
                crate::api::FORBID_LOCKED_FOLDER.into(),
            ));
        }
        Ok(())
    }

    /// Persists the change-set, applies every op to the in-memory index, then advances both
    /// epochs to the same value. The DB mutex serializes the whole operation, so no other RPC
    /// can observe a half-applied change-set.
    pub(crate) fn apply_change_set(&self, change_set: ChangeSet) -> Result<RpcResponse> {
        match self.apply_change_set_guarded(change_set, |_, _| Ok(()))? {
            Some(resp) => Ok(resp),
            None => Err(PhoenixError::InvalidInput(
                "change set contains no operations".into(),
            )),
        }
    }

    /// Like [`Self::apply_change_set`], but executes `filter` under the same writer DB mutex
    /// right before `apply_and_stamp` so invariants such as password-locked folder checks have
    /// zero TOCTOU window between validation and commit. Returns `Ok(None)` without writing
    /// anything if `filter` removes all operations.
    pub(crate) fn apply_change_set_guarded<F>(
        &self,
        mut change_set: ChangeSet,
        filter: F,
    ) -> Result<Option<RpcResponse>>
    where
        F: FnOnce(&PhoenixDb, &mut Vec<ChangeOp>) -> Result<()>,
    {
        let (epoch, applied_ops) = {
            let mut db = self.lock_db()?;
            self.refuse_read_only()?;
            filter(&db, &mut change_set.ops)?;
            if change_set.ops.is_empty() {
                return Ok(None);
            }
            let folders = if self.is_index_hydrated()
                && change_set.ops.iter().any(|op| {
                    matches!(
                        op,
                        ChangeOp::AddToFolder { .. } | ChangeOp::RemoveFromFolder { .. }
                    )
                }) {
                db.list_folders()?
            } else {
                Vec::new()
            };
            // Detect previously-public items being added to a password-protected folder so
            // `/api/sync/delta` can emit exact vault eviction tombstones without leaking other
            // vault items.
            let newly_evicted_ids: Vec<(u32, String)> = {
                let added_to_folder: Vec<(ItemId, FolderId)> = change_set
                    .ops
                    .iter()
                    .filter_map(|op| match op {
                        ChangeOp::AddToFolder { item_id, folder_id } => {
                            Some((*item_id, *folder_id))
                        }
                        _ => None,
                    })
                    .collect();
                if added_to_folder.is_empty() {
                    Vec::new()
                } else {
                    let snap = self.folder_lock_snapshot(&db)?;
                    if snap.all_protected_ids.is_empty() {
                        Vec::new()
                    } else {
                        let protected_set: HashSet<FolderId> =
                            snap.all_protected_ids.iter().copied().collect();
                        let candidate_ids: Vec<ItemId> = added_to_folder
                            .into_iter()
                            .filter(|(_, fid)| protected_set.contains(fid))
                            .map(|(iid, _)| iid)
                            .collect();
                        if candidate_ids.is_empty() {
                            Vec::new()
                        } else {
                            let already_protected =
                                db.locked_item_ids_among(&candidate_ids, &snap.all_protected_ids)?;
                            let mut out = Vec::new();
                            let mut seen = HashSet::new();
                            for iid in candidate_ids {
                                if !already_protected.contains(&iid)
                                    && seen.insert(iid)
                                    && let Ok(eid) = db.conn().query_row(
                                        "SELECT eagle_id FROM items WHERE id = ?1",
                                        [i64::from(iid.0)],
                                        |r| r.get::<_, String>(0),
                                    )
                                {
                                    out.push((iid.0, eid));
                                }
                            }
                            out
                        }
                    }
                }
            };
            let changes_before = db.conn().total_changes();
            let applied = db.apply_and_stamp(&change_set, &self.device_id)?;
            if !newly_evicted_ids.is_empty() {
                let mut evictions = Vec::with_capacity(newly_evicted_ids.len());
                for (id, eagle_id) in newly_evicted_ids {
                    let ts = applied
                        .modified
                        .iter()
                        .find(|(iid, _)| iid.0 == id)
                        .map(|(_, ts)| *ts)
                        .unwrap_or_else(crate::api::now_ms);
                    evictions.push((id, ts, eagle_id));
                }
                self.record_vault_evictions(evictions);
            }
            if !change_set.ops.iter().any(|op| {
                matches!(
                    op,
                    ChangeOp::MoveToTrash { .. } | ChangeOp::RestoreFromTrash { .. }
                )
            }) {
                self.similarity_cache
                    .metadata_write(db.conn().total_changes() - changes_before);
            }
            // Bump under the index write lock: `rebuild_index` validates its snapshot against
            // the epoch under the same lock, so a hydration can never publish over this change.
            let mut index = self.write_index();
            let epoch = self.bump_epoch();
            // Without a built index (lazy tray mode) only SQLite changes; the index is built
            // from the database on first use.
            if self.is_index_hydrated() {
                index.apply_change_ops(&change_set.ops, &folders);
                index.update_modified(&applied.modified);
            }
            index.epoch = epoch;
            drop(index);
            self.note_non_folder_write(&db, Some(changes_before));
            (epoch, applied.count)
        };
        Ok(Some(RpcResponse::ChangeSetApplied {
            id: change_set.id,
            epoch,
            applied_ops,
        }))
    }

    /// Reverts the change-set in SQLite and brings the index back in line, then advances both
    /// epochs together. Cached query handles stay valid: item ids do not change and their
    /// `epoch` field marks them stale.
    ///
    /// The writer mutex is held from the revert through the index publication (`db` -> `index`),
    /// so a reader never pairs reverted rows with a pre-undo index. What is done under it is
    /// proportional to the change set, never to the library: a change set made only of tag ops
    /// re-reads just the `(item, tag)` pairs it touched. Other change sets refresh the affected
    /// items, or invalidate the index for a lazy rebuild above `UNDO_PATCH_LIMIT`.
    pub(crate) fn undo_change_set(&self, id: ChangeSetId) -> Result<RpcResponse> {
        self.undo_change_set_inner(id, None, None, false)
    }

    /// [`Self::undo_change_set`] restricted to change sets recorded with `required_actor` and
    /// enforcing folder locks for `session_id` (`None` enforces MCP-strict locks against all
    /// password-protected folders).
    ///
    /// Both the actor check and the lock checks run under the same writer lock as the revert, so
    /// nothing is reverted if any op targets a locked item or folder.
    pub(crate) fn undo_change_set_for_session(
        &self,
        id: ChangeSetId,
        required_actor: Option<&str>,
        session_id: Option<u64>,
    ) -> Result<RpcResponse> {
        self.undo_change_set_inner(id, required_actor, session_id, true)
    }

    fn undo_change_set_inner(
        &self,
        id: ChangeSetId,
        required_actor: Option<&str>,
        session_id: Option<u64>,
        enforce_locks: bool,
    ) -> Result<RpcResponse> {
        let mut db = self.lock_db()?;
        self.refuse_read_only()?;
        if let Some(required) = required_actor {
            let actor: Option<String> = db
                .conn()
                .query_row(
                    "SELECT actor FROM change_sets WHERE id = ?1",
                    [id.0 as i64],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| PhoenixError::Storage(format!("read change set actor: {e}")))?;
            match actor {
                None => return Err(PhoenixError::NotFound(format!("change set {}", id.0))),
                Some(actor) if actor != required => {
                    return Err(PhoenixError::Unauthorized(format!(
                        "change set {} was not made by a paired phone's assistant",
                        id.0
                    )));
                }
                Some(_) => {}
            }
        }
        let ops = change_set_ops(&db, id)?;
        if enforce_locks && !ops.is_empty() {
            let locked_folders = self.locked_folder_set_for(&db, session_id)?;
            if !locked_folders.is_empty() {
                let mut item_ids: Vec<ItemId> = Vec::with_capacity(ops.len());
                for op in &ops {
                    match op {
                        ChangeOp::AddToFolder { item_id, folder_id }
                        | ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                            if locked_folders.contains(folder_id) {
                                return Err(PhoenixError::Unauthorized(
                                    crate::api::FORBID_LOCKED_FOLDER.into(),
                                ));
                            }
                            item_ids.push(*item_id);
                        }
                        other => item_ids.push(other.item_id()),
                    }
                }
                if !self
                    .locked_item_ids_among(&db, session_id, &item_ids)?
                    .is_empty()
                {
                    return Err(PhoenixError::Unauthorized(
                        crate::api::FORBID_LOCKED_FOLDER.into(),
                    ));
                }
            }
        }
        let changes_before = db.conn().total_changes();
        let outcome = db.undo_and_stamp(id, &self.device_id)?;
        let undone = outcome.count;
        if !self.is_index_hydrated() {
            let mut index = self.write_index();
            let epoch = self.bump_epoch();
            index.epoch = epoch;
            drop(index);
            self.note_non_folder_write(&db, Some(changes_before));
            return Ok(RpcResponse::ChangeSetUndone {
                id,
                epoch,
                undone_ops: undone,
            });
        }
        let tag_pairs: Option<Vec<(ItemId, TagId)>> = ops
            .iter()
            .map(|op| match op {
                ChangeOp::AddTag {
                    item_id, tag_id, ..
                }
                | ChangeOp::RemoveTag { item_id, tag_id }
                | ChangeOp::AcceptSuggestedTag { item_id, tag_id } => Some((*item_id, *tag_id)),
                _ => None,
            })
            .collect();
        let Some(pairs) = tag_pairs else {
            // Other ops: re-read the few items they touched, or drop the index for a large
            // change set (it is built again, outside this lock, by the next query).
            let mut touched: Vec<ItemId> = ops.iter().map(ChangeOp::item_id).collect();
            touched.sort_unstable_by_key(|item| item.0);
            touched.dedup();
            if touched.len() > UNDO_PATCH_LIMIT {
                self.invalidate_index(&db);
                let epoch = self.current_epoch();
                return Ok(RpcResponse::ChangeSetUndone {
                    id,
                    epoch,
                    undone_ops: undone,
                });
            }
            let mut items = Vec::with_capacity(touched.len());
            for item in touched {
                if let Some(item) = db.get_item(item)? {
                    items.push(item);
                }
            }
            let mut index = self.write_index();
            let epoch = self.bump_epoch();
            for item in &items {
                index.upsert_item(item);
            }
            index.epoch = epoch;
            drop(index);
            self.note_non_folder_write(&db, Some(changes_before));
            return Ok(RpcResponse::ChangeSetUndone {
                id,
                epoch,
                undone_ops: undone,
            });
        };
        let mut states = Vec::with_capacity(pairs.len());
        {
            let mut stmt = db
                .conn()
                .prepare_cached(
                    "SELECT suggested FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                )
                .map_err(|e| PhoenixError::Storage(format!("prepare undo tag read: {e}")))?;
            for (item, tag) in pairs {
                let state: Option<bool> = stmt
                    .query_row(rusqlite::params![item.0, tag.0], |row| {
                        row.get::<_, i64>(0).map(|v| v != 0)
                    })
                    .optional()
                    .map_err(|e| PhoenixError::Storage(format!("read undone tag: {e}")))?;
                states.push((item, tag, state));
            }
        }
        let mut index = self.write_index();
        let epoch = self.bump_epoch();
        index.set_tag_states(states, &[]);
        index.update_modified(&outcome.modified);
        index.epoch = epoch;
        drop(index);
        self.note_non_folder_write(&db, Some(changes_before));
        Ok(RpcResponse::ChangeSetUndone {
            id,
            epoch,
            undone_ops: undone,
        })
    }

    fn read_thumb(&self, id: ItemId, tier: ThumbTier) -> Option<Vec<u8>> {
        let store = self.thumbs.as_ref()?;
        match store.get_thumb(id, tier) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, item = id.0, "thumbnail read failed");
                None
            }
        }
    }

    pub fn bump_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Bumps the folder-specific revision so the cached [`FolderLockSnapshot`] is rebuilt on the
    /// next read. Must be called after any `phoenixd` write that mutates the `folders` table
    /// (`folder_api` writes, Eagle adopt/re-adopt).
    pub(crate) fn bump_folder_rev(&self) -> u64 {
        let rev = self.folder_rev.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut guard) = self.folder_locks.write() {
            *guard = None;
        }
        rev
    }

    #[cfg(test)]
    pub(crate) fn folder_lock_scan_count(&self) -> u64 {
        self.folder_lock_scans.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn lock_data_version_query_count(&self) -> u64 {
        self.lock_data_version_queries.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn set_session_unlock_ttl(&self, ttl: Duration) {
        self.session_unlock_ttl_ms
            .store(ttl.as_millis() as u64, Ordering::Release);
    }

    /// Advances the cached [`FolderLockCacheEntry`]'s `db_rev` across a `phoenixd` non-folder
    /// write (caller holds `self.db` after commit) so subsequent queries avoid rescanning the
    /// `folders` table while external commits still invalidate immediately.
    pub(crate) fn note_non_folder_write(&self, db: &PhoenixDb, changes_before: Option<u64>) {
        if !db.conn().is_autocommit() {
            return;
        }
        let cur_folder_rev = self.folder_rev.load(Ordering::Acquire);
        if let Some(ref version_conn) = self.version_conn {
            // Read `version_conn` FIRST (T1) and `self.db`'s `data_version` SECOND (T2 > T1).
            // Because `self.db`'s own `PRAGMA data_version` only changes on *other* connections'
            // commits, `w_dv == entry.writer_marker` proves no external commit landed before T2;
            // any external commit after T2 happens after T1 and will advance `version_conn` past
            // `v_dv` on the next read.
            let v_dv = match version_conn.lock() {
                Ok(guard) => guard
                    .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                    .ok()
                    .map(|v| v as u64),
                Err(_) => None,
            };
            let w_dv = db
                .conn()
                .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                .ok()
                .map(|v| v as u64);
            if let (Some(v_dv), Some(w_dv)) = (v_dv, w_dv)
                && let Ok(mut guard) = self.folder_locks.write()
                && let Some(ref mut entry) = *guard
                && entry.folder_rev == cur_folder_rev
                && entry.writer_marker == Some(w_dv)
            {
                entry.db_rev = v_dv;
            }
        } else if let Some(before) = changes_before
            && !db.conn().is_readonly(rusqlite::MAIN_DB).unwrap_or(false)
        {
            let after = db.conn().total_changes();
            if let Ok(mut guard) = self.folder_locks.write()
                && let Some(ref mut entry) = *guard
                && entry.folder_rev == cur_folder_rev
                && entry.writer_marker == Some(before)
            {
                entry.db_rev = after;
                entry.writer_marker = Some(after);
            }
        }
    }

    /// Returns `(boot_id, epoch, db_rev)` for boot-scoped conditional request validators (`ETag`).
    ///
    /// - `boot_id` is unique per `DaemonState` instance (daemon boot), preventing stale hits after
    ///   restarts or offline library swaps.
    /// - `epoch` advances on every mutation routed through `phoenixd`.
    /// - `db_rev` is SQLite's `PRAGMA data_version` on a dedicated read-only connection for
    ///   file-backed libraries (detecting direct commits from external processes such as Suzaku
    ///   Desktop), or `total_changes()` on the single connection for in-memory databases.
    pub(crate) fn directory_version(&self) -> Result<(u64, u64, u64)> {
        let epoch = self.current_epoch();
        let db_rev = if let Some(ref conn) = self.version_conn {
            #[cfg(test)]
            self.lock_data_version_queries
                .fetch_add(1, Ordering::AcqRel);
            let guard = conn
                .lock()
                .map_err(|_| PhoenixError::Storage("version connection lock poisoned".into()))?;
            let dv: i64 = guard
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .map_err(|e| PhoenixError::Storage(format!("read data_version: {e}")))?;
            dv as u64
        } else {
            let db = self.lock_db()?;
            db.conn().total_changes()
        };
        Ok((self.boot_id, epoch, db_rev))
    }

    /// Reads `(folder_rev, db_rev)` for lock-cache validation. Returns `None` when `db` is a
    /// read-only connection without a `version_conn` (where `total_changes()` would always be 0).
    fn lock_cache_revision(&self, db: &PhoenixDb) -> Result<Option<(u64, u64)>> {
        let folder_rev = self.folder_rev.load(Ordering::Acquire);
        let db_rev = if let Some(ref conn) = self.version_conn {
            #[cfg(test)]
            self.lock_data_version_queries
                .fetch_add(1, Ordering::AcqRel);
            let guard = conn
                .lock()
                .map_err(|_| PhoenixError::Storage("version connection lock poisoned".into()))?;
            let dv: i64 = guard
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .map_err(|e| PhoenixError::Storage(format!("read data_version: {e}")))?;
            dv as u64
        } else {
            if db.conn().is_readonly(rusqlite::MAIN_DB).unwrap_or(false) {
                return Ok(None);
            }
            db.conn().total_changes()
        };
        Ok(Some((folder_rev, db_rev)))
    }

    fn compute_lock_generation(all_protected_ids: &[FolderId]) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"suzaku-lock-topology-v2\0");
        for fid in all_protected_ids {
            hasher.update(&fid.0.to_le_bytes());
        }
        let digest = hasher.finalize();
        let bytes = digest.as_bytes();
        let mut out = String::with_capacity(19);
        out.push_str("v2:");
        for b in &bytes[..8] {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    fn build_folder_lock_snapshot(&self, db: &PhoenixDb) -> Result<Arc<FolderLockSnapshot>> {
        #[cfg(test)]
        self.folder_lock_scans.fetch_add(1, Ordering::AcqRel);

        let rows = phoenix_db::folders::scan_folder_lock_rows(db.conn())?;
        if rows.is_empty() {
            return Ok(Arc::new(FolderLockSnapshot {
                lock_generation: Self::compute_lock_generation(&[]),
                ..FolderLockSnapshot::default()
            }));
        }

        let mut parents: HashMap<FolderId, Option<FolderId>> = HashMap::with_capacity(rows.len());
        let mut externals: HashMap<FolderId, String> = HashMap::with_capacity(rows.len());
        let mut verifiers: HashMap<FolderId, String> = HashMap::new();
        let mut verifier_fingerprints: HashMap<
            FolderId,
            phoenix_core::folder_lock::VerifierFingerprint,
        > = HashMap::new();
        let mut direct_protected: HashSet<FolderId> = HashSet::new();
        for row in rows {
            parents.insert(row.id, row.parent_id);
            externals.insert(
                row.id,
                row.eagle_id
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| row.id.0.to_string()),
            );
            if let Some(verifier) = row.password_verifier {
                let fp = phoenix_core::folder_lock::VerifierFingerprint::from_verifier(&verifier);
                direct_protected.insert(row.id);
                verifiers.insert(row.id, verifier);
                verifier_fingerprints.insert(row.id, fp);
            }
        }
        let protected_chains =
            phoenix_core::folder_lock::build_protected_chains(&parents, &direct_protected);
        let mut all_protected_ids: Vec<FolderId> = protected_chains.keys().copied().collect();
        all_protected_ids.sort_unstable_by_key(|f| f.0);
        let mut all_protected_external_ids: Vec<String> =
            Vec::with_capacity(all_protected_ids.len());
        for fid in &all_protected_ids {
            let ext = externals
                .get(fid)
                .cloned()
                .unwrap_or_else(|| fid.0.to_string());
            all_protected_external_ids.push(ext);
        }
        all_protected_external_ids.sort_unstable();
        let lock_generation = Self::compute_lock_generation(&all_protected_ids);
        Ok(Arc::new(FolderLockSnapshot {
            verifiers,
            verifier_fingerprints,
            direct_protected,
            protected_chains,
            all_protected_ids,
            all_protected_external_ids,
            lock_generation,
        }))
    }

    /// Samples the writer-side marker used by [`Self::note_non_folder_write`] to decide whether
    /// an external process committed since the lock snapshot was built.
    fn sample_writer_marker(&self, db: &PhoenixDb, db_rev: u64) -> Option<u64> {
        if self.version_conn.is_some() {
            if !db.conn().is_readonly(rusqlite::MAIN_DB).unwrap_or(false) {
                db.conn()
                    .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                    .ok()
                    .map(|v| v as u64)
            } else {
                self.db.try_lock().ok().and_then(|writer| {
                    writer
                        .conn()
                        .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                        .ok()
                        .map(|v| v as u64)
                })
            }
        } else {
            Some(db_rev)
        }
    }

    /// Returns the cached [`FolderLockSnapshot`] for the current `(folder_rev, db_rev)`, building
    /// it once when invalidated.
    ///
    /// When `!db.conn().is_autocommit()` (inside an open read snapshot or uncommitted write
    /// transaction), this always computes locally from `db` without reading or populating the
    /// shared cache so uncommitted writes or stale WAL snapshots can never poison it.
    pub(crate) fn folder_lock_snapshot(&self, db: &PhoenixDb) -> Result<Arc<FolderLockSnapshot>> {
        if !db.conn().is_autocommit() {
            return self.build_folder_lock_snapshot(db);
        }
        let Some((folder_rev, db_rev)) = self.lock_cache_revision(db)? else {
            return self.build_folder_lock_snapshot(db);
        };
        if let Ok(guard) = self.folder_locks.read()
            && let Some(ref entry) = *guard
            && entry.folder_rev == folder_rev
            && entry.db_rev == db_rev
        {
            return Ok(Arc::clone(&entry.snapshot));
        }

        // Sample `writer_marker` BEFORE scanning `folders` and re-check AFTER scanning so an
        // external commit landing between the scan and cache insertion can never be baked into
        // `writer_marker` (which would otherwise let `note_non_folder_write` fast-forward `db_rev`
        // past the external lock).
        let writer_marker_before = self.sample_writer_marker(db, db_rev);
        let built = self.build_folder_lock_snapshot(db)?;
        // Double-check the revision AFTER scanning so a concurrent commit during the scan can
        // never populate the cache with a stale snapshot under a newer revision.
        if db.conn().is_autocommit() && self.lock_cache_revision(db)? == Some((folder_rev, db_rev))
        {
            let writer_marker_after = self.sample_writer_marker(db, db_rev);
            let writer_marker =
                writer_marker_before.filter(|before| writer_marker_after == Some(*before));
            if let Ok(mut guard) = self.folder_locks.write() {
                *guard = Some(FolderLockCacheEntry {
                    folder_rev,
                    db_rev,
                    writer_marker,
                    snapshot: Arc::clone(&built),
                });
            }
            // Immediately revoke any session unlock grants whose folder password was rotated,
            // changed, or cleared since the grant was issued.
            self.prune_stale_session_unlocks(&built.verifier_fingerprints);
        }
        Ok(built)
    }

    /// Removes any session unlock grants whose bound verifier fingerprint no longer matches
    /// `current_verifiers` (e.g. after password rotation, change, or clear/re-set).
    fn prune_stale_session_unlocks(
        &self,
        current_verifiers: &HashMap<FolderId, phoenix_core::folder_lock::VerifierFingerprint>,
    ) {
        let has_stale = {
            let Ok(guard) = self.unlocked_sessions.read() else {
                return;
            };
            if guard.is_empty() {
                return;
            }
            guard.values().any(|entry| {
                entry
                    .folders
                    .iter()
                    .any(|(fid, fp)| current_verifiers.get(fid) != Some(fp))
            })
        };
        if has_stale && let Ok(mut guard) = self.unlocked_sessions.write() {
            guard.retain(|_, entry| {
                entry
                    .folders
                    .retain(|fid, fp| current_verifiers.get(fid) == Some(fp));
                !entry.folders.is_empty()
            });
        }
    }

    /// Derives a deterministic non-zero session identifier from a valid bearer token.
    pub(crate) fn session_id_for_token(token: &str) -> u64 {
        let digest = blake3::hash(token.as_bytes());
        u64::from_le_bytes(
            digest.as_bytes()[..8]
                .try_into()
                .expect("blake3 digest has at least 8 bytes"),
        ) | 1
    }

    /// Drops any unlocked folder session associated with `session_id`.
    pub(crate) fn revoke_session(&self, session_id: u64) {
        if session_id == 0 {
            return;
        }
        if let Ok(mut guard) = self.unlocked_sessions.write() {
            guard.remove(&session_id);
        }
    }

    /// Drops any unlocked folder session associated with `token`.
    pub fn revoke_token(&self, token: &str) {
        self.revoke_session(Self::session_id_for_token(token));
    }

    fn elapsed_ms(&self) -> u64 {
        self.boot_instant.elapsed().as_millis() as u64
    }

    /// Folders explicitly unlocked by `session_id` during this daemon run that have not exceeded
    /// the idle TTL (refreshed on active use) AND whose bound password verifier still matches
    /// `current_verifiers`. Stale grants (password rotated, changed, or cleared) are failed closed
    /// and revoked immediately.
    pub(crate) fn unlocked_folders_for_session(
        &self,
        session_id: Option<u64>,
        current_verifiers: &HashMap<FolderId, phoenix_core::folder_lock::VerifierFingerprint>,
    ) -> HashSet<FolderId> {
        let Some(sid) = session_id.filter(|&sid| sid != 0) else {
            return HashSet::new();
        };
        let now_ms = self.elapsed_ms();
        let ttl_ms = self.session_unlock_ttl_ms.load(Ordering::Acquire);
        let (expired, has_stale) = {
            let Ok(guard) = self.unlocked_sessions.read() else {
                return HashSet::new();
            };
            let Some(entry) = guard.get(&sid) else {
                return HashSet::new();
            };
            let last_ms = entry.last_used_ms.load(Ordering::Acquire);
            if now_ms.saturating_sub(last_ms) >= ttl_ms {
                (true, false)
            } else {
                let stale = entry
                    .folders
                    .iter()
                    .any(|(fid, fp)| current_verifiers.get(fid) != Some(fp));
                if !stale {
                    entry.last_used_ms.store(now_ms, Ordering::Release);
                    return entry.folders.keys().copied().collect();
                }
                (false, true)
            }
        };
        if (expired || has_stale)
            && let Ok(mut guard) = self.unlocked_sessions.write()
        {
            let remove_session = match guard.get_mut(&sid) {
                Some(entry) => {
                    if now_ms.saturating_sub(entry.last_used_ms.load(Ordering::Acquire)) >= ttl_ms {
                        true
                    } else {
                        entry
                            .folders
                            .retain(|fid, fp| current_verifiers.get(fid) == Some(fp));
                        if entry.folders.is_empty() {
                            true
                        } else {
                            entry.last_used_ms.store(now_ms, Ordering::Release);
                            let valid: HashSet<FolderId> = entry.folders.keys().copied().collect();
                            return valid;
                        }
                    }
                }
                None => false,
            };
            if remove_session {
                guard.remove(&sid);
            }
        }
        HashSet::new()
    }

    /// Digest of `session_id`'s unlocked folder set (and bound verifier fingerprints) mixed into
    /// conditional HTTP `ETag`s so `GET /api/folder/list` and `GET /api/library/info` revalidate
    /// immediately after unlock, lock, or password rotation.
    pub(crate) fn session_unlock_etag_bits(&self, session_id: Option<u64>) -> u64 {
        let Some(sid) = session_id.filter(|&sid| sid != 0) else {
            return 0;
        };
        let now_ms = self.elapsed_ms();
        let ttl_ms = self.session_unlock_ttl_ms.load(Ordering::Acquire);
        let grants: Vec<(u32, phoenix_core::folder_lock::VerifierFingerprint)> = {
            let Ok(guard) = self.unlocked_sessions.read() else {
                return 0;
            };
            let Some(entry) = guard.get(&sid) else {
                return 0;
            };
            if now_ms.saturating_sub(entry.last_used_ms.load(Ordering::Acquire)) >= ttl_ms
                || entry.folders.is_empty()
            {
                return 0;
            }
            entry.folders.iter().map(|(&f, &fp)| (f.0, fp)).collect()
        };
        if grants.is_empty() {
            return 0;
        }
        let mut sorted = grants;
        sorted.sort_unstable_by_key(|(id, _)| *id);
        let mut hasher = blake3::Hasher::new();
        for (id, fp) in sorted {
            hasher.update(&id.to_le_bytes());
            hasher.update(fp.as_bytes());
        }
        let digest = hasher.finalize();
        u64::from_le_bytes(
            digest.as_bytes()[..8]
                .try_into()
                .expect("blake3 digest has at least 8 bytes"),
        ) | 1
    }

    /// Records explicit `(item_id, evicted_at_ms, eagle_id)` vault eviction entries when a
    /// previously public item transitions into a password-protected folder.
    pub(crate) fn record_vault_evictions(
        &self,
        items: impl IntoIterator<Item = (u32, i64, String)>,
    ) {
        if let Ok(mut tracker) = self.vault_evictions.lock() {
            tracker.push_evictions(items);
        }
    }

    /// Marks visible (non-protected) item IDs as observed-public so a subsequent out-of-process
    /// move into a locked folder is recognized as a genuine eviction.
    pub(crate) fn note_observed_public_items(&self, ids: impl IntoIterator<Item = u32>) {
        if let Ok(mut tracker) = self.vault_evictions.lock()
            && tracker.initialized
        {
            for id in ids {
                tracker.observed_public.insert(id);
                if id > tracker.max_scanned_id {
                    tracker.max_scanned_id = id;
                }
            }
        }
    }

    /// Reconciles the in-memory vault eviction tracker against the current SQLite read snapshot
    /// and returns `(eviction_floor_ms, evictions_after_since)` for `/api/sync/delta`.
    ///
    /// Never emits pre-existing vault items or brand-new items created directly inside a locked
    /// folder — ONLY items that were previously public and transitioned into a protected folder.
    pub(crate) fn reconcile_and_list_vault_evictions(
        &self,
        db: &PhoenixDb,
        all_protected: &[FolderId],
        since_ms: Option<i64>,
        page_end_ms: Option<i64>,
    ) -> Result<(i64, Vec<(i64, String)>)> {
        let rev = self
            .lock_cache_revision(db)?
            .map(|(folder_rev, db_rev)| (folder_rev, db_rev, self.current_epoch()));
        let mut tracker = self
            .vault_evictions
            .lock()
            .map_err(|_| PhoenixError::Storage("vault eviction tracker poisoned".into()))?;

        if !tracker.initialized {
            let mut pub_sql = String::from("SELECT i.id FROM items i WHERE 1 = 1");
            let mut pub_args = Vec::new();
            crate::api::append_excluded_folders_clause(
                &mut pub_sql,
                &mut pub_args,
                "i.id",
                all_protected,
            );
            let mut stmt = db.conn().prepare(&pub_sql).map_err(|e| {
                PhoenixError::Storage(format!("prepare baseline public items: {e}"))
            })?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(pub_args), |r| r.get::<_, u32>(0))
                .map_err(|e| PhoenixError::Storage(format!("query baseline public items: {e}")))?;
            for row in rows {
                let id = row.map_err(|e| {
                    PhoenixError::Storage(format!("read baseline public item: {e}"))
                })?;
                tracker.observed_public.insert(id);
            }
            drop(stmt);

            let max_id: u32 = db
                .conn()
                .query_row("SELECT COALESCE(MAX(id), 0) FROM items", [], |r| r.get(0))
                .map_err(|e| PhoenixError::Storage(format!("read baseline max item id: {e}")))?;
            tracker.max_scanned_id = max_id;

            if !all_protected.is_empty() {
                let mut prot_sql =
                    String::from("SELECT COALESCE(MAX(i.modified_at_ms), 0) FROM items i WHERE ");
                let mut prot_args = Vec::new();
                crate::api::append_folder_membership_exists_pub(
                    &mut prot_sql,
                    &mut prot_args,
                    "i.id",
                    all_protected,
                );
                let max_prot_mod: i64 = db
                    .conn()
                    .query_row(&prot_sql, rusqlite::params_from_iter(prot_args), |r| {
                        r.get(0)
                    })
                    .map_err(|e| {
                        PhoenixError::Storage(format!("read baseline protected modified_at: {e}"))
                    })?;
                tracker.floor_ms = tracker.floor_ms.max(max_prot_mod);
            }
            tracker.initialized = true;
            tracker.last_revision = rev;
        } else if rev.is_none() || tracker.last_revision != rev {
            // 1. Add any newly created public items (id > max_scanned_id) to `observed_public`.
            //    Brand-new items created directly inside a protected folder are excluded here, so
            //    they can NEVER trigger a vault eviction tombstone.
            let prev_max = tracker.max_scanned_id;
            let current_max: u32 = db
                .conn()
                .query_row("SELECT COALESCE(MAX(id), 0) FROM items", [], |r| r.get(0))
                .map_err(|e| PhoenixError::Storage(format!("read max item id: {e}")))?;
            if current_max > prev_max {
                let mut new_pub_sql = String::from("SELECT i.id FROM items i WHERE i.id > ?1");
                let mut new_pub_args = vec![rusqlite::types::Value::Integer(i64::from(prev_max))];
                crate::api::append_excluded_folders_clause(
                    &mut new_pub_sql,
                    &mut new_pub_args,
                    "i.id",
                    all_protected,
                );
                let mut stmt = db
                    .conn()
                    .prepare(&new_pub_sql)
                    .map_err(|e| PhoenixError::Storage(format!("prepare new public items: {e}")))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(new_pub_args), |r| {
                        r.get::<_, u32>(0)
                    })
                    .map_err(|e| PhoenixError::Storage(format!("query new public items: {e}")))?;
                for row in rows {
                    let id = row
                        .map_err(|e| PhoenixError::Storage(format!("read new public item: {e}")))?;
                    tracker.observed_public.insert(id);
                }
                drop(stmt);
                tracker.max_scanned_id = current_max;
            }

            // 2. Detect previously observed public items that are now in a protected folder.
            if !all_protected.is_empty() && !tracker.observed_public.is_empty() {
                let mut prot_sql =
                    String::from("SELECT i.id, i.eagle_id, i.modified_at_ms FROM items i WHERE ");
                let mut prot_args = Vec::new();
                crate::api::append_folder_membership_exists_pub(
                    &mut prot_sql,
                    &mut prot_args,
                    "i.id",
                    all_protected,
                );
                let mut stmt = db
                    .conn()
                    .prepare(&prot_sql)
                    .map_err(|e| PhoenixError::Storage(format!("prepare protected scan: {e}")))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(prot_args), |r| {
                        Ok((
                            r.get::<_, u32>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    })
                    .map_err(|e| PhoenixError::Storage(format!("query protected scan: {e}")))?;
                let mut transitioned = Vec::new();
                for row in rows {
                    let (id, eagle_id, modified_at_ms) = row
                        .map_err(|e| PhoenixError::Storage(format!("read protected item: {e}")))?;
                    if tracker.observed_public.contains(id) {
                        let evicted_at_ms = if modified_at_ms > tracker.floor_ms
                            && since_ms.is_none_or(|s| modified_at_ms > s)
                        {
                            modified_at_ms
                        } else {
                            modified_at_ms
                                .max(crate::api::now_ms())
                                .max(tracker.floor_ms.saturating_add(1))
                                .max(since_ms.map_or(0, |s| s.saturating_add(1)))
                        };
                        transitioned.push((id, evicted_at_ms, eagle_id));
                    }
                }
                drop(stmt);
                if !transitioned.is_empty() {
                    tracker.push_evictions(transitioned);
                }
            }
            tracker.last_revision = rev;
        }

        let floor_ms = tracker.floor_ms;
        let Some(since) = since_ms.filter(|&s| s > 0) else {
            return Ok((floor_ms, Vec::new()));
        };
        let mut matched: Vec<(i64, String)> = tracker
            .entries
            .iter()
            .filter(|(ts, _)| *ts > since && page_end_ms.is_none_or(|end| *ts <= end))
            .cloned()
            .collect();
        matched.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok((floor_ms, matched))
    }

    /// Computes the exact same ETag unlock fingerprint as [`Self::session_unlock_etag_bits`],
    /// directly from an already-snapshotted `unlocked` folder set so the emitted ETag and the
    /// serialized response body are always atomically consistent.
    pub(crate) fn unlock_etag_bits_for_set(
        unlocked: &HashSet<FolderId>,
        verifier_fingerprints: &HashMap<FolderId, phoenix_core::folder_lock::VerifierFingerprint>,
    ) -> u64 {
        if unlocked.is_empty() {
            return 0;
        }
        let mut sorted: Vec<(u32, phoenix_core::folder_lock::VerifierFingerprint)> = unlocked
            .iter()
            .filter_map(|fid| verifier_fingerprints.get(fid).map(|&fp| (fid.0, fp)))
            .collect();
        if sorted.is_empty() {
            return 0;
        }
        sorted.sort_unstable_by_key(|(id, _)| *id);
        let mut hasher = blake3::Hasher::new();
        for (id, fp) in sorted {
            hasher.update(&id.to_le_bytes());
            hasher.update(fp.as_bytes());
        }
        let digest = hasher.finalize();
        u64::from_le_bytes(
            digest.as_bytes()[..8]
                .try_into()
                .expect("blake3 digest has at least 8 bytes"),
        ) | 1
    }

    /// Sorted ids of every folder (and descendant) currently locked for `session_id` (`None`
    /// returns every password-protected folder regardless of session unlocks, used by delta sync
    /// and MCP).
    pub(crate) fn locked_folder_ids_for(
        &self,
        db: &PhoenixDb,
        session_id: Option<u64>,
    ) -> Result<Vec<FolderId>> {
        let snap = self.folder_lock_snapshot(db)?;
        if snap.all_protected_ids.is_empty() {
            // Even when no folders are currently protected, validate/revoke any leftover grants
            // for this session so clearing and re-setting a password never resurrects a grant.
            if session_id.is_some() && self.unlocked_sessions.read().is_ok_and(|g| !g.is_empty()) {
                let _ = self.unlocked_folders_for_session(session_id, &snap.verifier_fingerprints);
            }
            return Ok(Vec::new());
        }
        let unlocked = self.unlocked_folders_for_session(session_id, &snap.verifier_fingerprints);
        if unlocked.is_empty() {
            return Ok(snap.all_protected_ids.clone());
        }
        Ok(phoenix_core::folder_lock::locked_folder_ids(
            &snap.protected_chains,
            &unlocked,
        ))
    }

    pub(crate) fn locked_folder_set_for(
        &self,
        db: &PhoenixDb,
        session_id: Option<u64>,
    ) -> Result<HashSet<FolderId>> {
        Ok(self
            .locked_folder_ids_for(db, session_id)?
            .into_iter()
            .collect())
    }

    /// Batched lock check: returns every id in `item_ids` that belongs to at least one folder
    /// locked for `session_id`, delegating to `phoenix_db::folders::locked_item_ids_among_in_conn`.
    pub(crate) fn locked_item_ids_among(
        &self,
        db: &PhoenixDb,
        session_id: Option<u64>,
        item_ids: &[ItemId],
    ) -> Result<HashSet<ItemId>> {
        if item_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let locked_folders = self.locked_folder_ids_for(db, session_id)?;
        db.locked_item_ids_among(item_ids, &locked_folders)
    }

    pub(crate) fn record_session_unlock(
        &self,
        session_id: u64,
        folder_id: FolderId,
        verifier_fp: phoenix_core::folder_lock::VerifierFingerprint,
    ) {
        if session_id == 0 {
            return;
        }
        let now_ms = self.elapsed_ms();
        let ttl_ms = self.session_unlock_ttl_ms.load(Ordering::Acquire);
        if let Ok(mut guard) = self.unlocked_sessions.write() {
            guard.retain(|_, v| {
                now_ms.saturating_sub(v.last_used_ms.load(Ordering::Acquire)) < ttl_ms
            });
            let entry = guard.entry(session_id).or_insert_with(|| UnlockedSession {
                folders: HashMap::new(),
                last_used_ms: AtomicU64::new(now_ms),
            });
            entry.folders.insert(folder_id, verifier_fp);
            entry.last_used_ms.store(now_ms, Ordering::Release);
        }
    }

    pub(crate) fn clear_session_unlocks(&self, session_id: u64, folder_ids: &[FolderId]) {
        if session_id == 0 {
            return;
        }
        if let Ok(mut guard) = self.unlocked_sessions.write()
            && let Some(entry) = guard.get_mut(&session_id)
        {
            for fid in folder_ids {
                entry.folders.remove(fid);
            }
            if entry.folders.is_empty() {
                guard.remove(&session_id);
            }
        }
    }

    /// Verifies `candidate` against an Eagle `password` verifier (Argon2id PHC, SHA-256 hex, or
    /// plaintext), delegating to the canonical `phoenix_core::folder_lock` policy.
    pub(crate) fn verify_folder_password(verifier: &str, candidate: &str) -> bool {
        phoenix_core::folder_lock::verify_folder_password(verifier, candidate)
    }

    /// A read-only connection from the pool. Each call starts at the next slot (round-robin),
    /// takes the first idle one from there, and only when all are busy waits on its start slot,
    /// so overflow spreads across the pool instead of convoying on one connection.
    pub(crate) fn read_db(&self) -> Result<MutexGuard<'_, PhoenixDb>> {
        let count = self.readers.len();
        if count == 0 {
            // A private in-memory database has exactly one connection.
            return self.lock_db();
        }
        let start = self.next_reader.fetch_add(1, Ordering::Relaxed) % count;
        for offset in 0..count {
            if let Ok(connection) = self.readers[(start + offset) % count].try_lock() {
                return Ok(connection);
            }
        }
        self.readers[start]
            .lock()
            .map_err(|_| PhoenixError::Storage("reader lock poisoned".into()))
    }

    /// Number of pooled read-only connections (0 for an in-memory database).
    #[cfg(test)]
    pub(crate) fn reader_count(&self) -> usize {
        self.readers.len()
    }

    pub(crate) fn lock_db(&self) -> Result<MutexGuard<'_, PhoenixDb>> {
        self.db
            .lock()
            .map_err(|_| PhoenixError::Storage("database writer mutex poisoned".into()))
    }

    fn read_index(&self) -> RwLockReadGuard<'_, LibraryIndex> {
        self.index
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_index(&self) -> RwLockWriteGuard<'_, LibraryIndex> {
        self.index
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_queries(&self) -> RwLockWriteGuard<'_, QueryCache> {
        self.queries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Most items an undo patches into the index one by one; a bigger change set drops it.
const UNDO_PATCH_LIMIT: usize = 64;

/// The ops of a recorded change set (empty when it is unknown).
fn change_set_ops(db: &PhoenixDb, id: ChangeSetId) -> Result<Vec<ChangeOp>> {
    let ops_json: Option<String> = db
        .conn()
        .query_row(
            "SELECT ops_json FROM change_sets WHERE id = ?1",
            [id.0 as i64],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| PhoenixError::Storage(format!("read change set ops: {e}")))?;
    match ops_json {
        Some(json) => serde_json::from_str(&json)
            .map_err(|e| PhoenixError::Storage(format!("parse change set ops: {e}"))),
        None => Ok(Vec::new()),
    }
}

fn error_code(error: &PhoenixError) -> &'static str {
    match error {
        PhoenixError::NotFound(_) => "not_found",
        PhoenixError::InvalidInput(_) => "invalid_input",
        PhoenixError::Storage(_) => "storage",
        PhoenixError::Io(_) => "io",
        PhoenixError::Protocol(_) => "protocol",
        PhoenixError::Unauthorized(_) => "unauthorized",
        PhoenixError::ReadOnly(_) => "read_only",
        PhoenixError::Unsupported(_) => "unsupported",
    }
}

fn new_boot_id() -> u64 {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        let value = u64::from_le_bytes(bytes);
        if value != 0 {
            return value;
        }
    }
    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

pub(crate) fn summary_from_row(row: ItemSummaryRow) -> ItemSummary {
    ItemSummary {
        id: row.id,
        name: row.name,
        ext: row.ext,
        kind: row.kind,
        size_bytes: row.size_bytes,
        width: row.width,
        height: row.height,
        duration_ms: row.duration_ms,
        created_at_ms: row.created_at_ms,
        rating: row.rating,
        content_rating: row.content_rating,
        favourite: row.favourite,
        seen: row.seen,
        folders: row.folders,
        thumbhash: row.thumbhash,
        palettes: row.palettes,
    }
}

/// Item ids matching `text`, honouring `include_trashed`.
///
/// `PhoenixDb::search_fts` always drops trashed rows, so the trashed half of an
/// `include_trashed` query is matched here over the same indexed columns, with the same
/// whitespace-token AND semantics and a case-insensitive substring test per token.
fn text_hit_ids(db: &PhoenixDb, text: &str, include_trashed: bool) -> Result<Vec<ItemId>> {
    let _tx = if include_trashed && db.conn().is_autocommit() {
        Some(
            rusqlite::Transaction::new_unchecked(
                db.conn(),
                rusqlite::TransactionBehavior::Deferred,
            )
            .map_err(|e| PhoenixError::Storage(format!("begin text search read tx: {e}")))?,
        )
    } else {
        None
    };
    // `search_fts` clamps the limit to `i64`, so this asks for the complete hit set instead of a
    // silently truncated prefix.
    let mut hits = db.search_fts(text, i64::MAX as usize)?;
    if include_trashed {
        hits.extend(trashed_text_hits(db, text)?);
    }
    Ok(hits)
}

fn trashed_text_hits(db: &PhoenixDb, text: &str) -> Result<Vec<ItemId>> {
    let tokens: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT id, name, annotation, url, tags_text FROM items
             WHERE trashed_at_ms IS NOT NULL ORDER BY id",
        )
        .map_err(|e| PhoenixError::Storage(format!("prepare trashed text scan: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| PhoenixError::Storage(format!("query trashed text scan: {e}")))?;
    let mut hits = Vec::new();
    for row in rows {
        let (id, name, annotation, url, tags_text) =
            row.map_err(|e| PhoenixError::Storage(format!("read trashed text row: {e}")))?;
        let haystack = format!(
            "{name}\n{}\n{}\n{tags_text}",
            annotation.as_deref().unwrap_or_default(),
            url.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        if tokens.iter().all(|token| haystack.contains(token.as_str())) {
            hits.push(ItemId(to_u32(id, "trashed item id")?));
        }
    }
    Ok(hits)
}

/// Scales `width`/`height` so the longest edge fits `max_edge`, rounding up to at least 1px.
fn scaled_dims(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest == 0 || longest <= max_edge {
        return (width, height);
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    (
        (f64::from(width) * scale).round().max(1.0) as u32,
        (f64::from(height) * scale).round().max(1.0) as u32,
    )
}

fn to_u32(value: i64, field: &str) -> Result<u32> {
    u32::try_from(value)
        .map_err(|_| PhoenixError::Storage(format!("{field} {value} does not fit in u32")))
}

fn to_u8(value: i64, field: &str) -> Result<u8> {
    u8::try_from(value)
        .map_err(|_| PhoenixError::Storage(format!("{field} {value} does not fit in u8")))
}

type FolderLinks = Vec<(FolderId, Option<FolderId>)>;
type TagLinks = Vec<(TagId, Option<TagId>)>;

/// Reads `(id, parent_id)` for every tag row so tests can compare incremental updates against
/// a full `rebuild_recursive_tag_links` pass.
#[cfg(test)]
fn read_tag_links(db: &PhoenixDb) -> Option<TagLinks> {
    let mut stmt = db
        .conn()
        .prepare_cached("SELECT id, parent_id FROM tags")
        .ok()?;
    let rows = stmt
        .query_map([], |row| {
            let id = TagId(row.get::<_, u32>(0)?);
            let parent = row.get::<_, Option<u32>>(1)?.map(TagId);
            Ok((id, parent))
        })
        .ok()?;
    rows.collect::<rusqlite::Result<TagLinks>>().ok()
}

/// Streams the tables consumed by [`LibraryIndex`] inside one read-only WAL transaction,
/// projecting only indexed columns directly into [`LibraryIndexBuilder`] without materializing
/// `Vec<Item>` or intermediate per-item relation maps.
fn scan_library_for_index(db: &PhoenixDb) -> Result<(LibraryIndexBuilder, FolderLinks, TagLinks)> {
    scan_library_for_index_with_hook(db, None)
}

fn scan_library_for_index_with_hook(
    db: &PhoenixDb,
    after_snapshot_pinned: Option<&dyn Fn()>,
) -> Result<(LibraryIndexBuilder, FolderLinks, TagLinks)> {
    let conn = db.conn();
    let _tx = if conn.is_autocommit() {
        Some(
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Deferred)
                .map_err(|e| PhoenixError::Storage(format!("begin index scan read tx: {e}")))?,
        )
    } else {
        None
    };

    // First query pins the WAL read snapshot for all five tables.
    let mut folder_links = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached(INDEX_FOLDERS_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare index folder scan: {e}")))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| PhoenixError::Storage(format!("query index folders: {e}")))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| PhoenixError::Storage(format!("read index folder row: {e}")))?
        {
            let id = FolderId(to_u32(
                row.get::<_, i64>(0)
                    .map_err(|e| PhoenixError::Storage(format!("read index folder id: {e}")))?,
                "folder id",
            )?);
            let parent_id = match row
                .get::<_, Option<i64>>(1)
                .map_err(|e| PhoenixError::Storage(format!("read index folder parent: {e}")))?
            {
                Some(parent) => Some(FolderId(to_u32(parent, "folder parent id")?)),
                None => None,
            };
            folder_links.push((id, parent_id));
        }
    }

    let mut tag_links = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached(INDEX_TAGS_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare index tag scan: {e}")))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| PhoenixError::Storage(format!("query index tags: {e}")))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| PhoenixError::Storage(format!("read index tag row: {e}")))?
        {
            let id = TagId(to_u32(
                row.get::<_, i64>(0)
                    .map_err(|e| PhoenixError::Storage(format!("read index tag id: {e}")))?,
                "tag id",
            )?);
            let parent_id = match row
                .get::<_, Option<i64>>(1)
                .map_err(|e| PhoenixError::Storage(format!("read index tag parent: {e}")))?
            {
                Some(parent) => Some(TagId(to_u32(parent, "tag parent id")?)),
                None => None,
            };
            tag_links.push((id, parent_id));
        }
    }

    if let Some(hook) = after_snapshot_pinned {
        hook();
    }

    let max_id: Option<i64> = conn
        .query_row("SELECT MAX(id) FROM items", [], |row| row.get(0))
        .map_err(|e| PhoenixError::Storage(format!("read max item id for index: {e}")))?;
    let capacity = max_id
        .and_then(|m| m.checked_add(1))
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
        .min(MAX_INDEX_PREALLOC_CAPACITY);
    let mut builder = LibraryIndexBuilder::with_capacity(capacity);

    {
        let mut stmt = conn
            .prepare_cached(INDEX_ITEMS_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare index item scan: {e}")))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| PhoenixError::Storage(format!("query index items: {e}")))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| PhoenixError::Storage(format!("read index item row: {e}")))?
        {
            let col_err = |field: &'static str| {
                move |e: rusqlite::Error| PhoenixError::Storage(format!("read index {field}: {e}"))
            };
            let row_str = |idx: usize, field: &'static str| -> Result<&str> {
                row.get_ref(idx)
                    .map_err(col_err(field))?
                    .as_str()
                    .map_err(|e| PhoenixError::Storage(format!("read index {field}: {e}")))
            };
            let id = ItemId(to_u32(
                row.get::<_, i64>(0).map_err(col_err("item id"))?,
                "item id",
            )?);
            let name = row_str(1, "item name")?;
            let ext = row_str(2, "item ext")?;
            let kind = MediaKind::from_str_or_other(row_str(3, "item kind")?);
            let size_bytes = u64::try_from(row.get::<_, i64>(4).map_err(col_err("item size"))?)
                .map_err(|_| PhoenixError::Storage("negative item size".into()))?;
            let width = to_u32(
                row.get::<_, i64>(5).map_err(col_err("item width"))?,
                "item width",
            )?;
            let height = to_u32(
                row.get::<_, i64>(6).map_err(col_err("item height"))?,
                "item height",
            )?;
            let created_at_ms = row.get::<_, i64>(7).map_err(col_err("created_at_ms"))?;
            let modified_at_ms = row.get::<_, i64>(8).map_err(col_err("modified_at_ms"))?;
            let rating = clamp_rating(
                row.get::<_, i64>(9)
                    .map_err(col_err("item rating"))?
                    .clamp(0, 5) as u8,
            );
            let content_rating = ContentRating::from_str_or_unrated(row_str(10, "content_rating")?);
            let favourite = row.get::<_, i64>(11).map_err(col_err("favourite"))? != 0;
            let seen = row.get::<_, i64>(12).map_err(col_err("seen"))? != 0;
            let trashed = row.get::<_, i64>(13).map_err(col_err("trashed"))? != 0;

            builder.push_item(&IndexedItemRef {
                id,
                name,
                ext,
                kind,
                size_bytes,
                width,
                height,
                created_at_ms,
                modified_at_ms,
                rating,
                content_rating,
                favourite,
                seen,
                trashed,
            });
        }
    }

    {
        let mut stmt = conn
            .prepare_cached(INDEX_ITEM_FOLDERS_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare item folders: {e}")))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| PhoenixError::Storage(format!("query item folders: {e}")))?;
        let mut current_folder: Option<(FolderId, RoaringBitmap)> = None;
        while let Some(row) = rows
            .next()
            .map_err(|e| PhoenixError::Storage(format!("read item folder link: {e}")))?
        {
            let folder_id = FolderId(to_u32(
                row.get::<_, i64>(0)
                    .map_err(|e| PhoenixError::Storage(format!("read item folder id: {e}")))?,
                "item folder id",
            )?);
            let item_id = to_u32(
                row.get::<_, i64>(1)
                    .map_err(|e| PhoenixError::Storage(format!("read item folder item id: {e}")))?,
                "item folder item id",
            )?;
            match current_folder.as_mut() {
                Some((cur, bm)) if *cur == folder_id => {
                    bm.insert(item_id);
                }
                _ => {
                    if let Some((prev_id, prev_bm)) = current_folder.take() {
                        builder.merge_folder_direct(prev_id, prev_bm);
                    }
                    let mut bm = RoaringBitmap::new();
                    bm.insert(item_id);
                    current_folder = Some((folder_id, bm));
                }
            }
        }
        if let Some((prev_id, prev_bm)) = current_folder {
            builder.merge_folder_direct(prev_id, prev_bm);
        }
    }

    {
        let mut stmt = conn
            .prepare_cached(INDEX_ITEM_TAGS_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare index item tags: {e}")))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| PhoenixError::Storage(format!("query index item tags: {e}")))?;
        let mut current_tag: Option<(TagId, bool, RoaringBitmap)> = None;
        while let Some(row) = rows
            .next()
            .map_err(|e| PhoenixError::Storage(format!("read index item tag: {e}")))?
        {
            let tag_id = TagId(to_u32(
                row.get::<_, i64>(0)
                    .map_err(|e| PhoenixError::Storage(format!("read index tag id: {e}")))?,
                "item tag id",
            )?);
            let suggested = row
                .get::<_, i64>(1)
                .map_err(|e| PhoenixError::Storage(format!("read index tag suggested: {e}")))?
                != 0;
            let item_id = to_u32(
                row.get::<_, i64>(2)
                    .map_err(|e| PhoenixError::Storage(format!("read index tag item id: {e}")))?,
                "item tag item id",
            )?;
            match current_tag.as_mut() {
                Some((cur_tag, cur_suggested, bm))
                    if *cur_tag == tag_id && *cur_suggested == suggested =>
                {
                    bm.insert(item_id);
                }
                _ => {
                    if let Some((prev_tag, prev_suggested, prev_bm)) = current_tag.take() {
                        builder.merge_tag_bitmap(prev_tag, prev_suggested, prev_bm);
                    }
                    let mut bm = RoaringBitmap::new();
                    bm.insert(item_id);
                    current_tag = Some((tag_id, suggested, bm));
                }
            }
        }
        if let Some((prev_tag, prev_suggested, prev_bm)) = current_tag {
            builder.merge_tag_bitmap(prev_tag, prev_suggested, prev_bm);
        }
    }

    {
        let mut stmt = conn
            .prepare_cached(INDEX_ITEM_PALETTES_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare item palettes: {e}")))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| PhoenixError::Storage(format!("query item palettes: {e}")))?;
        // Track dominant swatch per item in O(1) memory; ties break to the later `rank`,
        // matching `Iterator::max_by` in `BitmapStore::dominant_oklab_bin`.
        let mut current_palette: Option<(u32, f32, u8)> = None;
        while let Some(row) = rows
            .next()
            .map_err(|e| PhoenixError::Storage(format!("read item palette: {e}")))?
        {
            let item_id = to_u32(
                row.get::<_, i64>(0).map_err(|e| {
                    PhoenixError::Storage(format!("read item palette item id: {e}"))
                })?,
                "item palette item id",
            )?;
            let raw_ratio = row
                .get::<_, f64>(1)
                .map_err(|e| PhoenixError::Storage(format!("read item palette ratio: {e}")))?;
            let ratio = if raw_ratio.is_finite() {
                raw_ratio.clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let oklab_bin = to_u8(
                row.get::<_, i64>(2).map_err(|e| {
                    PhoenixError::Storage(format!("read item palette oklab bin: {e}"))
                })?,
                "palette oklab bin",
            )?;
            match current_palette.as_mut() {
                Some((cur_item, best_ratio, best_bin)) if *cur_item == item_id => {
                    if ratio.total_cmp(best_ratio) != std::cmp::Ordering::Less {
                        *best_ratio = ratio;
                        *best_bin = oklab_bin;
                    }
                }
                _ => {
                    if let Some((prev_item, _, prev_bin)) = current_palette.take() {
                        builder.push_dominant_oklab_bin(ItemId(prev_item), prev_bin);
                    }
                    current_palette = Some((item_id, ratio, oklab_bin));
                }
            }
        }
        if let Some((prev_item, _, prev_bin)) = current_palette {
            builder.push_dominant_oklab_bin(ItemId(prev_item), prev_bin);
        }
    }

    Ok((builder, folder_links, tag_links))
}

/// Rewrites the flattened Eagle folder tree onto the rows already in SQLite, reusing ids by
/// `eagle_id` and preserving local-only state (`pinned`, `cover_item_id`). Existing rows are
/// read and new ids allocated inside one `BEGIN IMMEDIATE` transaction
/// ([`phoenix_db::folders::reconcile_eagle_folders`]), so a folder the desktop created or
/// synced meanwhile is never overwritten and never takes the same id.
fn upsert_eagle_folders(
    db: &mut PhoenixDb,
    flat: &FlattenedEagleRoot,
) -> Result<HashMap<String, FolderId>> {
    let flat_to_real = phoenix_db::folders::reconcile_eagle_folders(db, &flat.folders)?;
    Ok(flat
        .eagle_folder_id_to
        .iter()
        .filter_map(|(eagle, id)| flat_to_real.get(id).map(|real| (eagle.clone(), *real)))
        .collect())
}

/// Upserts the root `metadata.json` tag groups, mapping flattened ids onto the stored ids
/// (tag groups are unique by name, so re-adopting keeps the original row).
fn upsert_eagle_tag_groups(
    db: &mut PhoenixDb,
    flat: &FlattenedEagleRoot,
) -> Result<HashMap<TagGroupId, TagGroupId>> {
    let mut lookup = HashMap::with_capacity(flat.tag_groups.len());
    for group in &flat.tag_groups {
        let id = db.upsert_tag_group(group)?;
        lookup.insert(group.id, id);
    }
    Ok(lookup)
}

fn tag_group_for(
    flat: &FlattenedEagleRoot,
    group_lookup: &HashMap<TagGroupId, TagGroupId>,
    name: &str,
) -> Option<TagGroupId> {
    flat.tag_to_group
        .get(name)
        .and_then(|group| group_lookup.get(group).copied())
}

/// Tag ids and group membership already in SQLite, kept in sync while adopting.
///
/// Tags are unique by name, so an adopted name reuses its row; when Eagle reports a different
/// group for a known name the row is re-upserted so `ListTags` never reports stale membership.
struct TagBook {
    ids: HashMap<String, TagId>,
    groups: HashMap<String, Option<TagGroupId>>,
}

impl TagBook {
    fn load(db: &PhoenixDb) -> Result<Self> {
        let mut ids = HashMap::new();
        let mut groups = HashMap::new();
        for tag in db.list_tags()? {
            groups.insert(tag.name.clone(), tag.group_id);
            ids.insert(tag.name, tag.id);
        }
        Ok(Self { ids, groups })
    }

    fn ensure(
        &mut self,
        db: &mut PhoenixDb,
        name: &str,
        group_id: Option<TagGroupId>,
    ) -> Result<TagId> {
        let current_group = self.groups.get(name).copied().flatten();
        if let Some(&id) = self.ids.get(name) {
            if current_group != group_id {
                db.upsert_tag(&Tag {
                    id,
                    name: name.to_string(),
                    group_id,
                    parent_id: None,
                })?;
                self.groups.insert(name.to_string(), group_id);
            }
            return Ok(id);
        }
        let id = db.upsert_tag(&Tag {
            id: TagId(0),
            name: name.to_string(),
            group_id,
            parent_id: None,
        })?;
        self.ids.insert(name.to_string(), id);
        self.groups.insert(name.to_string(), group_id);
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::Provenance;
    use phoenix_core::{
        ChangeOp, ChangeSetState, ColorSwatch, EagleId, Filter, Folder, Query, SortDir, SortKey,
    };
    use std::collections::HashSet;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn read_db_round_robins_across_the_reader_pool_and_skips_busy_slots() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("library.db");
        drop(DaemonState::open_lazy(&db_path).expect("create db"));
        let state = DaemonState::open_lazy(&db_path).expect("open state");
        assert_eq!(state.reader_count(), READER_CONNECTIONS);
        const {
            assert!(
                READER_CONNECTIONS > 2,
                "pool is larger than the old 2-slot pool"
            )
        };
        let writer: *const PhoenixDb = &*state.lock_db().expect("writer");
        let address = |guard: &MutexGuard<'_, PhoenixDb>| -> *const PhoenixDb { &**guard };

        // Sequential (uncontended) acquisitions rotate through every slot instead of reusing
        // the first one each time.
        let mut seen = Vec::new();
        for _ in 0..READER_CONNECTIONS * 2 {
            let guard = state.read_db().expect("reader");
            seen.push(address(&guard));
        }
        let distinct: HashSet<_> = seen.iter().copied().collect();
        assert_eq!(distinct.len(), READER_CONNECTIONS, "every reader is used");
        assert!(
            !distinct.contains(&writer),
            "readers never hand out the writer"
        );
        assert_eq!(seen[..READER_CONNECTIONS], seen[READER_CONNECTIONS..]);

        // While all but one reader is held, every new acquisition gets the free one without
        // blocking, whichever slot the round-robin cursor starts at.
        let held: Vec<_> = (0..READER_CONNECTIONS - 1)
            .map(|_| state.read_db().expect("hold reader"))
            .collect();
        let held_addresses: HashSet<_> = held.iter().map(address).collect();
        let free = distinct
            .difference(&held_addresses)
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(free.len(), 1);
        for _ in 0..READER_CONNECTIONS * 2 {
            let guard = state.read_db().expect("free reader");
            assert_eq!(address(&guard), free[0]);
        }
        drop(held);
    }

    #[test]
    fn read_db_overflow_waits_on_different_slots_not_always_the_first() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("library.db");
        drop(DaemonState::open_lazy(&db_path).expect("create db"));
        let state = DaemonState::open_lazy(&db_path).expect("open state");
        let (tx, rx) = mpsc::channel();
        let waiters = std::thread::scope(|scope| {
            // Every reader is busy, so each overflow call must block on its start slot.
            let held: Vec<_> = (0..READER_CONNECTIONS)
                .map(|_| state.read_db().expect("hold reader"))
                .collect();
            let addresses: Vec<usize> = held
                .iter()
                .map(|guard| &**guard as *const PhoenixDb as usize)
                .collect();
            for _ in 0..READER_CONNECTIONS {
                let tx = tx.clone();
                let state = &state;
                scope.spawn(move || {
                    let guard = state.read_db().expect("overflow reader");
                    tx.send(&*guard as *const PhoenixDb as usize).expect("send");
                    // Hold briefly so a waiter cannot simply reuse a just-released slot.
                    std::thread::sleep(Duration::from_millis(50));
                });
            }
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                rx.try_recv().is_err(),
                "overflow callers wait while all are busy"
            );
            drop(held);
            addresses
        });
        drop(tx);
        let got: HashSet<usize> = rx.iter().collect();
        assert!(got.iter().all(|a| waiters.contains(a)));
        assert!(
            got.len() > 1,
            "overflow spread over several readers instead of convoying on readers[0]"
        );
    }

    fn write_file(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        fs::write(path, body).expect("write fixture file");
    }

    /// Synthetic Eagle library: two folders (nested), one tag group, two valid items (one
    /// Japanese-named) and one corrupt item directory.
    fn synthetic_library() -> TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();

        write_file(
            &root.join("metadata.json"),
            r##"{
                "folders": [
                    {
                        "id": "FOLDERROOT01",
                        "name": "Root",
                        "children": [{ "id": "FOLDERSUB002", "name": "Sub" }]
                    }
                ],
                "tagsGroups": [
                    { "id": "GROUPGRP0001", "name": "Genre", "tags": ["cat", "dog"], "color": "#FF0000" }
                ],
                "modificationTime": 1234,
                "applicationVersion": "4.0.0"
            }"##,
        );

        write_file(
            &root.join("images/A1.info/metadata.json"),
            r##"{
                "id": "A1",
                "name": "白猫メイド",
                "ext": "jpg",
                "size": 2048,
                "width": 800,
                "height": 600,
                "btime": 1000,
                "mtime": 2000,
                "star": 3,
                "tags": ["cat"],
                "folders": ["FOLDERROOT01"],
                "palettes": [{ "color": [255, 0, 0], "ratio": 0.6 }]
            }"##,
        );
        fs::write(root.join("images/A1.info/白猫メイド.jpg"), b"jpeg-bytes")
            .expect("write item asset");

        write_file(
            &root.join("images/A2.info/metadata.json"),
            r##"{
                "id": "A2",
                "name": "sunset",
                "ext": "png",
                "size": 1024,
                "width": 1024,
                "height": 512,
                "btime": 500,
                "mtime": 500,
                "tags": ["dog"],
                "folders": ["FOLDERSUB002"]
            }"##,
        );
        fs::write(root.join("images/A2.info/sunset.png"), b"png-bytes").expect("write item asset");

        write_file(&root.join("images/BROKEN.info/metadata.json"), "{not json");

        dir
    }

    fn adopted_state() -> (TempDir, DaemonState) {
        let library = synthetic_library();
        let state = DaemonState::open_in_memory().expect("open state");
        state
            .adopt_eagle_library(library.path())
            .expect("adopt library");
        (library, state)
    }

    fn open_default_query(state: &DaemonState) -> QueryHandle {
        match state.handle_rpc(RpcRequest::OpenQuery {
            query: Query::default(),
        }) {
            RpcResponse::QueryOpened { handle, .. } => handle,
            other => panic!("expected QueryOpened, got {other:?}"),
        }
    }

    fn item_row(state: &DaemonState, id: ItemId) -> Item {
        let db = state.lock_db().expect("lock db");
        db.get_item(id)
            .expect("read item")
            .unwrap_or_else(|| panic!("item {} missing", id.0))
    }

    #[test]
    fn batch_update_readers_only_see_complete_publications() {
        let (_library, state) = adopted_state();
        state.ensure_index_hydrated().unwrap();
        let original = item_row(&state, ItemId(1));
        let mut rows = Vec::new();
        for id in 1..=256 {
            let mut row = original.clone();
            row.id = ItemId(id);
            row.rating = 0;
            rows.push(row);
        }
        let initial = state.current_epoch();
        let mut index = LibraryIndex::build_from_items(&rows, &[]);
        index.epoch = initial;
        *state.write_index() = index;
        let mut changed = rows.clone();
        for row in &mut changed {
            row.rating = 5;
            row.modified_at_ms += 1;
        }
        // Race one read against each write. Rendezvous again before the next write
        // so the reader cannot run entirely before or after the series.
        std::thread::scope(|scope| {
            let (send, receive) = mpsc::sync_channel(0);
            let reader = &state;
            scope.spawn(move || {
                for before in receive {
                    let index = reader.read_index();
                    assert!(index.epoch == before || index.epoch == before + 1);
                    let updated = !(index.epoch - initial).is_multiple_of(2);
                    let rating = if updated { 5 } else { 0 };
                    assert!(index.columns.rating[1..].iter().all(|&r| r == rating));
                    assert_eq!(index.bitmaps.by_rating[rating as usize].len(), 256);
                    assert_eq!(index.orders.by_rating_desc, (1..=256).collect::<Vec<_>>());
                }
            });
            let db = state.lock_db().unwrap();
            for batch in [&changed, &rows].into_iter().cycle().take(32) {
                let edits: Vec<_> = batch
                    .iter()
                    .map(|row| (row, Some(row.tags.as_slice())))
                    .collect();
                send.send(state.current_epoch()).unwrap();
                state.index_items_rewritten(&db, &edits);
            }
        });
        assert_eq!(state.current_epoch(), initial + 32);
    }

    #[test]
    fn open_lazy_defers_index_build_until_first_index_query() {
        let library = synthetic_library();
        let data = tempfile::tempdir().expect("data dir");
        let db_path = data.path().join("phoenix.db");
        {
            let seeded = DaemonState::open(&db_path).expect("open state");
            seeded.adopt_eagle_library(library.path()).expect("adopt");
        }

        let state = DaemonState::open_lazy(&db_path).expect("open lazy");
        assert!(!state.is_index_hydrated());
        assert_eq!(state.read_index().columns.len(), 0);

        // DB-backed requests never trigger the build.
        assert!(matches!(
            state.handle_rpc(RpcRequest::GetStats),
            RpcResponse::Stats(_)
        ));
        assert!(!state.is_index_hydrated());

        let handle = open_default_query(&state);
        assert!(state.is_index_hydrated());
        assert_eq!(state.read_index().columns.len(), 3);
        assert!(matches!(
            state.handle_rpc(RpcRequest::CloseQuery { handle }),
            RpcResponse::QueryClosed
        ));
    }

    fn tag_change_set(id: u64, ops: Vec<ChangeOp>) -> ChangeSet {
        ChangeSet {
            id: ChangeSetId(id),
            summary: "tags".into(),
            actor: "autotag".into(),
            created_at_ms: 10,
            state: ChangeSetState::Proposed,
            ops,
        }
    }

    fn add_tag_op(item: u32, tag: u32) -> ChangeOp {
        ChangeOp::AddTag {
            item_id: ItemId(item),
            tag_id: TagId(tag),
            suggested: false,
            provenance: Provenance {
                source: "ai:wd3-v1".into(),
                updated_at_ms: 10,
                confidence_bps: None,
            },
        }
    }

    fn tag_hits(state: &DaemonState, tag: u32) -> Vec<u32> {
        let index = state.read_index();
        index
            .bitmaps
            .by_tag
            .get(&TagId(tag))
            .map(|bitmap| bitmap.iter().collect())
            .unwrap_or_default()
    }

    #[test]
    fn apply_change_set_on_a_cold_daemon_does_not_build_the_index() {
        let library = synthetic_library();
        let data = tempfile::tempdir().expect("data dir");
        let db_path = data.path().join("phoenix.db");
        {
            let seeded = DaemonState::open(&db_path).expect("open state");
            seeded.adopt_eagle_library(library.path()).expect("adopt");
        }
        let state = DaemonState::open_lazy(&db_path).expect("open lazy");
        let before = state.current_epoch();
        let applied = state.handle_rpc(RpcRequest::ApplyChangeSet {
            change_set: tag_change_set(21, vec![add_tag_op(2, 1)]),
        });
        assert!(
            matches!(applied, RpcResponse::ChangeSetApplied { .. }),
            "{applied:?}"
        );
        assert!(
            !state.is_index_hydrated(),
            "a change set must not build the index"
        );
        assert_eq!(state.current_epoch(), before + 1);
        assert_eq!(state.read_index().epoch, before + 1);
        let undone = state.handle_rpc(RpcRequest::UndoChangeSet {
            id: ChangeSetId(21),
        });
        assert!(
            matches!(undone, RpcResponse::ChangeSetUndone { .. }),
            "{undone:?}"
        );
        assert!(!state.is_index_hydrated(), "nor must its undo");
        assert_eq!(state.current_epoch(), before + 2);
        assert_eq!(state.read_index().epoch, before + 2);
        // The index built later sees the database as it is.
        open_default_query(&state);
        assert_eq!(tag_hits(&state, 1), vec![1]);
    }

    #[test]
    fn mixed_undo_restores_last_tag_and_committed_timestamp() {
        let (_library, state) = adopted_state();
        let id = ItemId(1);
        let change_set = tag_change_set(
            23,
            vec![
                ChangeOp::RemoveTag {
                    item_id: id,
                    tag_id: TagId(1),
                },
                ChangeOp::SetFavourite {
                    item_id: id,
                    favourite: true,
                },
            ],
        );
        state.apply_change_set(change_set).unwrap();
        let applied = item_row(&state, id);
        assert!(applied.tags.is_empty());
        assert!(applied.favourite);
        assert!(!state.read_index().bitmaps.tagged.contains(id.0));

        let before = state.current_epoch();
        state.undo_change_set(ChangeSetId(23)).unwrap();
        let restored = item_row(&state, id);
        assert_eq!(restored.tags.len(), 1);
        assert_eq!(restored.tags[0].tag_id, TagId(1));
        assert!(!restored.tags[0].suggested);
        assert!(!restored.favourite);
        assert!(restored.modified_at_ms > applied.modified_at_ms);
        assert!(state.is_index_hydrated());
        let index = state.read_index();
        assert_eq!(index.epoch, before + 1);
        assert_eq!(index.epoch, state.current_epoch());
        assert!(index.bitmaps.tagged.contains(id.0));
        assert!(index.bitmaps.by_tag[&TagId(1)].contains(id.0));
        assert!(!index.bitmaps.favourites.contains(id.0));
        assert_eq!(index.columns.modified_at_ms[1], restored.modified_at_ms);
    }

    #[test]
    fn concurrent_tag_readers_see_only_complete_epochs() {
        let (_library, state) = adopted_state();
        let start = state.current_epoch();
        let db = state.lock_db().unwrap();
        // Rendezvous before every publication. The reader can win or lose the
        // race for the lock, but the entire snapshot must belong to one epoch.
        let (publish, read) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            let state = &state;
            scope.spawn(move || {
                while let Ok(next) = read.recv() {
                    let index = state.read_index();
                    let version = index.epoch - start;
                    assert!(version == next || version + 1 == next);
                    let present = version.is_multiple_of(2);
                    for id in [1, 2] {
                        assert_eq!(index.bitmaps.tagged.contains(id), present);
                        assert_eq!(index.bitmaps.by_tag[&TagId(id)].contains(id), present);
                        if version > 0 {
                            assert_eq!(index.columns.modified_at_ms[id as usize], version as i64);
                        }
                    }
                }
            });
            let remove = [
                (ItemId(1), vec![], vec![TagId(1)]),
                (ItemId(2), vec![], vec![TagId(2)]),
            ];
            let add = [
                (ItemId(1), vec![TagId(1)], vec![]),
                (ItemId(2), vec![TagId(2)], vec![]),
            ];
            for version in 1_u64..=100 {
                publish.send(version).unwrap();
                let edits = if version.is_multiple_of(2) {
                    &add
                } else {
                    &remove
                };
                let stamp = version as i64;
                state.index_tags_edited(
                    &db,
                    edits,
                    false,
                    &[(ItemId(1), stamp), (ItemId(2), stamp)],
                    &[],
                );
            }
            drop(publish);
        });
        assert_eq!(state.current_epoch(), start + 100);
        assert_eq!(state.read_index().epoch, start + 100);
    }

    #[test]
    fn undo_of_tag_ops_patches_the_index_to_what_a_rebuild_would_give() {
        let (_library, state) = adopted_state();
        let mut suggestion = add_tag_op(2, 1);
        if let ChangeOp::AddTag { suggested, .. } = &mut suggestion {
            *suggested = true;
        }
        let seeded = state.handle_rpc(RpcRequest::ApplyChangeSet {
            change_set: tag_change_set(20, vec![suggestion]),
        });
        assert!(matches!(seeded, RpcResponse::ChangeSetApplied { .. }));
        let before = tag_hits(&state, 1);
        let applied = state.handle_rpc(RpcRequest::ApplyChangeSet {
            change_set: tag_change_set(
                22,
                vec![
                    ChangeOp::AcceptSuggestedTag {
                        item_id: ItemId(2),
                        tag_id: TagId(1),
                    },
                    add_tag_op(1, 2),
                    ChangeOp::RemoveTag {
                        item_id: ItemId(1),
                        tag_id: TagId(1),
                    },
                ],
            ),
        });
        assert!(
            matches!(applied, RpcResponse::ChangeSetApplied { .. }),
            "{applied:?}"
        );
        assert_eq!(tag_hits(&state, 1), vec![2]);
        let expected_epoch = state.current_epoch() + 1;
        let undone = state.handle_rpc(RpcRequest::UndoChangeSet {
            id: ChangeSetId(22),
        });
        assert!(
            matches!(undone, RpcResponse::ChangeSetUndone { .. }),
            "{undone:?}"
        );
        assert!(state.is_index_hydrated(), "a tag undo keeps the index");
        assert_eq!(tag_hits(&state, 1), before);
        assert_eq!(state.current_epoch(), expected_epoch);
        let db = state.lock_db().unwrap();
        let (builder, links, tag_links) = scan_library_for_index(&db).unwrap();
        let rebuilt = builder.finish_with_tags(&links, &tag_links);
        let patched = state.read_index();
        assert_eq!(patched.epoch, expected_epoch);
        assert!(patched.bitmaps.by_suggested_tag[&TagId(1)].contains(2));
        assert_eq!(patched.bitmaps.by_tag, rebuilt.bitmaps.by_tag);
        assert_eq!(
            patched.bitmaps.by_suggested_tag,
            rebuilt.bitmaps.by_suggested_tag
        );
        assert_eq!(patched.bitmaps.tagged, rebuilt.bitmaps.tagged);
        assert_eq!(
            patched.columns.modified_at_ms,
            rebuilt.columns.modified_at_ms
        );
        assert_eq!(
            patched.orders.by_modified_desc,
            rebuilt.orders.by_modified_desc
        );
    }

    #[test]
    fn adopt_eagle_library_populates_db_and_index() {
        let (_library, state) = adopted_state();

        {
            let db = state.lock_db().expect("lock db");
            assert_eq!(db.list_folders().expect("folders").len(), 2);
            assert_eq!(db.list_tag_groups().expect("groups").len(), 1);
            assert_eq!(db.list_tags().expect("tags").len(), 2);
            assert_eq!(db.count_items(true).expect("items"), 2);
        }

        let first = item_row(&state, ItemId(1));
        assert_eq!(first.name, "白猫メイド");
        assert_eq!(first.ext, "jpg");
        assert_eq!(first.kind, MediaKind::Image);
        assert_eq!(first.size_bytes, 2048);
        assert_eq!(first.rating, 3);
        assert_eq!(first.folders, vec![FolderId(1)]);
        assert_eq!(first.tags.len(), 1);
        assert_eq!(first.tags[0].tag_id, TagId(1));
        assert_eq!(first.palettes.len(), 1);
        assert_eq!(first.eagle_id, EagleId("A1".into()));

        let folders = {
            let db = state.lock_db().expect("lock db");
            db.list_folders().expect("folders")
        };
        let sub = folders
            .iter()
            .find(|folder| folder.name == "Sub")
            .expect("sub folder");
        assert_eq!(sub.parent_id, Some(FolderId(1)));

        {
            let index = state.read_index();
            assert_eq!(index.epoch, state.current_epoch());
            assert_eq!(index.columns.name_lower[1], "白猫メイド");
            assert_eq!(index.columns.rating[1], 3);
            assert!(index.bitmaps.by_folder_direct[&FolderId(1)].contains(1));
            assert!(index.bitmaps.by_folder_recursive[&FolderId(1)].contains(2));
            assert!(index.bitmaps.by_tag[&TagId(1)].contains(1));
        }

        // Re-adopting keeps dense ids stable instead of duplicating rows.
        state
            .adopt_eagle_library(_library.path())
            .expect("re-adopt library");
        let db = state.lock_db().expect("lock db");
        assert_eq!(db.count_items(true).expect("items"), 2);
        assert_eq!(db.list_folders().expect("folders").len(), 2);
        assert_eq!(db.list_tags().expect("tags").len(), 2);
    }

    #[test]
    fn adopt_keeps_folders_the_user_created_before_it() {
        let library = synthetic_library();
        let state = DaemonState::open_in_memory().expect("open state");
        {
            let db = state.lock_db().expect("lock db");
            // Created in the desktop (no Eagle id) under id 1 - the id the first Eagle folder
            // of the tree would take if ids were handed out by tree position.
            db.conn()
                .execute(
                    "INSERT INTO folders (id, name, modified_at_ms, sort_order, pinned)
                     VALUES (1, 'Mine', 0, 0, 1)",
                    [],
                )
                .expect("user folder");
            assert_eq!(db.list_folders().expect("folders").len(), 1);
        }
        state.adopt_eagle_library(library.path()).expect("adopt");
        let folders = {
            let db = state.lock_db().expect("lock db");
            db.list_folders().expect("folders")
        };
        assert_eq!(folders.len(), 3);
        let mine = folders.iter().find(|f| f.id == FolderId(1)).expect("kept");
        assert_eq!(mine.name, "Mine");
        assert!(mine.pinned);
        let root = folders
            .iter()
            .find(|f| f.eagle_id.is_some() && f.parent_id.is_none());
        let root = root.expect("eagle root folder");
        assert!(root.id.0 > 1);
        assert_eq!(item_row(&state, ItemId(1)).folders, vec![root.id]);
    }

    #[test]
    fn adopt_progress_counts_skipped_corrupt_directories() {
        let library = synthetic_library();
        let state = DaemonState::open_in_memory().expect("open state");
        let progress = state
            .adopt_eagle_library(library.path())
            .expect("adopt library");
        assert_eq!(progress.scanned_dirs, 3);
        assert_eq!(progress.parsed_items, 2);
        assert_eq!(progress.skipped_items, 1);
    }

    #[test]
    fn adopt_rejects_directories_that_are_not_eagle_libraries() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = DaemonState::open_in_memory().expect("open state");
        let error = state
            .adopt_eagle_library(dir.path())
            .expect_err("missing metadata.json");
        assert!(matches!(error, PhoenixError::NotFound(_)));
    }

    #[test]
    fn open_query_and_fetch_window_resolve_cjk_text_hits() {
        let (_library, state) = adopted_state();

        let query = Query {
            filter: Filter {
                text_query: Some("白猫メ".into()),
                ..Filter::default()
            },
            sort_key: SortKey::CreatedAt,
            sort_dir: SortDir::Desc,
        };
        let (handle, epoch, total) = match state.handle_rpc(RpcRequest::OpenQuery { query }) {
            RpcResponse::QueryOpened {
                handle,
                epoch,
                total_count,
            } => (handle, epoch, total_count),
            other => panic!("expected QueryOpened, got {other:?}"),
        };
        assert_eq!(total, 1);
        assert_eq!(epoch, state.current_epoch());

        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle,
            offset: 0,
            limit: 10,
        })) {
            RpcResponse::Window(window) => {
                assert_eq!(window.handle, handle);
                assert_eq!(window.total_count, 1);
                assert_eq!(window.offset, 0);
                assert_eq!(window.items.len(), 1);
                assert_eq!(window.items[0].id, ItemId(1));
                assert_eq!(window.items[0].name, "白猫メイド");
                assert_eq!(window.items[0].folders, vec![FolderId(1)]);
                assert_eq!(window.items[0].rating, 3);
            }
            other => panic!("expected Window, got {other:?}"),
        }

        // Past the end of the window the batch is empty but the handle stays usable.
        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle,
            offset: 5,
            limit: 10,
        })) {
            RpcResponse::Window(window) => assert!(window.items.is_empty()),
            other => panic!("expected Window, got {other:?}"),
        }

        // Two-character CJK terms fall back to LIKE inside `search_fts`.
        let short = Query {
            filter: Filter {
                text_query: Some("白猫".into()),
                ..Filter::default()
            },
            ..Query::default()
        };
        match state.handle_rpc(RpcRequest::OpenQuery { query: short }) {
            RpcResponse::QueryOpened { total_count, .. } => assert_eq!(total_count, 1),
            other => panic!("expected QueryOpened, got {other:?}"),
        }

        // A text query that matches nothing yields an empty, still-valid handle.
        let none = Query {
            filter: Filter {
                text_query: Some("zzzz-not-present".into()),
                ..Filter::default()
            },
            ..Query::default()
        };
        match state.handle_rpc(RpcRequest::OpenQuery { query: none }) {
            RpcResponse::QueryOpened { total_count, .. } => assert_eq!(total_count, 0),
            other => panic!("expected QueryOpened, got {other:?}"),
        }
    }

    #[test]
    fn apply_and_undo_change_set_keep_db_index_and_epoch_in_lockstep() {
        let (_library, state) = adopted_state();
        let before = state.current_epoch();
        assert_eq!(state.read_index().epoch, before);

        let target = ItemId(2);
        let change_set = ChangeSet {
            id: ChangeSetId(7),
            summary: "rate and favourite".into(),
            actor: "user".into(),
            created_at_ms: 5_000,
            state: ChangeSetState::Proposed,
            ops: vec![
                ChangeOp::SetRating {
                    item_id: target,
                    rating: 5,
                },
                ChangeOp::SetFavourite {
                    item_id: target,
                    favourite: true,
                },
                ChangeOp::AddToFolder {
                    item_id: target,
                    folder_id: FolderId(1),
                },
                ChangeOp::RenameItem {
                    item_id: target,
                    name: "Sunset Overdrive".into(),
                },
            ],
        };

        let applied_epoch = match state.handle_rpc(RpcRequest::ApplyChangeSet {
            change_set: change_set.clone(),
        }) {
            RpcResponse::ChangeSetApplied {
                id,
                epoch,
                applied_ops,
            } => {
                assert_eq!(id, ChangeSetId(7));
                assert_eq!(applied_ops, 4);
                epoch
            }
            other => panic!("expected ChangeSetApplied, got {other:?}"),
        };
        assert!(applied_epoch > before);
        assert_eq!(state.current_epoch(), applied_epoch);

        {
            let index = state.read_index();
            assert_eq!(index.epoch, applied_epoch);
            assert_eq!(index.columns.rating[2], 5);
            assert!(index.bitmaps.favourites.contains(2));
            assert!(index.bitmaps.by_folder_direct[&FolderId(1)].contains(2));
            assert_eq!(index.columns.name_lower[2], "sunset overdrive");
        }
        {
            let item = item_row(&state, target);
            assert_eq!(item.rating, 5);
            assert!(item.favourite);
            assert_eq!(item.name, "Sunset Overdrive");
            assert!(item.folders.contains(&FolderId(1)));
        }

        let undone_epoch = match state.handle_rpc(RpcRequest::UndoChangeSet { id: ChangeSetId(7) })
        {
            RpcResponse::ChangeSetUndone {
                id,
                epoch,
                undone_ops,
            } => {
                assert_eq!(id, ChangeSetId(7));
                assert_eq!(undone_ops, 4);
                epoch
            }
            other => panic!("expected ChangeSetUndone, got {other:?}"),
        };
        assert!(undone_epoch > applied_epoch);
        assert_eq!(state.current_epoch(), undone_epoch);

        {
            let index = state.read_index();
            assert_eq!(index.epoch, undone_epoch);
            assert_eq!(index.columns.rating[2], 0);
            assert!(!index.bitmaps.favourites.contains(2));
            assert!(
                index
                    .bitmaps
                    .by_folder_direct
                    .get(&FolderId(1))
                    .is_none_or(|members| !members.contains(2))
            );
            assert_eq!(index.columns.name_lower[2], "sunset");
        }
        {
            let item = item_row(&state, target);
            assert_eq!(item.rating, 0);
            assert!(!item.favourite);
            assert_eq!(item.name, "sunset");
            assert_eq!(item.folders, vec![FolderId(2)]);
        }
    }

    #[test]
    fn apply_change_set_failure_leaves_index_and_epoch_untouched() {
        let (_library, state) = adopted_state();
        let before = state.current_epoch();
        let change_set = ChangeSet {
            id: ChangeSetId(11),
            summary: "ghost".into(),
            actor: "user".into(),
            created_at_ms: 1,
            state: ChangeSetState::Proposed,
            ops: vec![ChangeOp::SetRating {
                item_id: ItemId(999),
                rating: 4,
            }],
        };
        match state.handle_rpc(RpcRequest::ApplyChangeSet { change_set }) {
            RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("expected Error, got {other:?}"),
        }
        assert_eq!(state.current_epoch(), before);
        assert_eq!(state.read_index().epoch, before);
    }

    #[test]
    fn rpc_variants_cover_stats_metadata_and_thumbnails() {
        let (_library, state) = adopted_state();

        match state.handle_rpc(RpcRequest::Ping) {
            RpcResponse::Pong { daemon_version } => {
                assert_eq!(daemon_version, env!("CARGO_PKG_VERSION"))
            }
            other => panic!("expected Pong, got {other:?}"),
        }

        match state.handle_rpc(RpcRequest::GetStats) {
            RpcResponse::Stats(stats) => {
                assert_eq!(stats.epoch, state.current_epoch());
                assert_eq!(stats.total_items, 2);
                assert_eq!(stats.total_folders, 2);
                assert_eq!(stats.total_tags, 2);
                assert_eq!(stats.total_bytes, 2048 + 1024);
                assert_eq!(stats.pending_ai_jobs, 0);
            }
            other => panic!("expected Stats, got {other:?}"),
        }

        match state.handle_rpc(RpcRequest::ListFolders) {
            RpcResponse::Folders(folders) => assert_eq!(folders.len(), 2),
            other => panic!("expected Folders, got {other:?}"),
        }
        match state.handle_rpc(RpcRequest::GetFolder { id: FolderId(2) }) {
            RpcResponse::Folder(folder) => {
                assert_eq!(folder.name, "Sub");
                assert_eq!(folder.item_count, 1);
            }
            other => panic!("expected Folder, got {other:?}"),
        }
        match state.handle_rpc(RpcRequest::GetFolder { id: FolderId(404) }) {
            RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("expected Error, got {other:?}"),
        }
        match state.handle_rpc(RpcRequest::ListTags) {
            RpcResponse::Tags(tags) => {
                assert_eq!(tags.len(), 2);
                assert!(tags.iter().all(|tag| tag.group_id == Some(TagGroupId(1))));
            }
            other => panic!("expected Tags, got {other:?}"),
        }
        match state.handle_rpc(RpcRequest::ListTagGroups) {
            RpcResponse::TagGroups(groups) => {
                assert_eq!(groups.len(), 1);
                assert_eq!(groups[0].name, "Genre");
                assert_eq!(groups[0].color_hex, "#ff0000");
            }
            other => panic!("expected TagGroups, got {other:?}"),
        }
        match state.handle_rpc(RpcRequest::GetItem { id: ItemId(2) }) {
            RpcResponse::Item(item) => assert_eq!(item.name, "sunset"),
            other => panic!("expected Item, got {other:?}"),
        }
        match state.handle_rpc(RpcRequest::GetItem { id: ItemId(404) }) {
            RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("expected Error, got {other:?}"),
        }

        // No thumbnail store configured and no inline thumbhash: an empty batch, not an error.
        match state.handle_rpc(RpcRequest::FetchThumbs(ThumbRequest {
            tier: ThumbTier::T1Grid,
            item_ids: vec![ItemId(1), ItemId(404)],
        })) {
            RpcResponse::Thumbs(frame) => {
                assert_eq!(frame.tier, ThumbTier::T1Grid);
                assert!(frame.entries.is_empty());
            }
            other => panic!("expected Thumbs, got {other:?}"),
        }
    }

    #[test]
    fn fetch_window_and_close_query_reject_unknown_handles() {
        let state = DaemonState::open_in_memory().expect("open state");
        let handle = open_default_query(&state);
        match state.handle_rpc(RpcRequest::CloseQuery { handle }) {
            RpcResponse::QueryClosed => {}
            other => panic!("expected QueryClosed, got {other:?}"),
        }
        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle,
            offset: 0,
            limit: 10,
        })) {
            RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn query_cache_evicts_the_least_recently_used_handle() {
        let state = DaemonState::open_in_memory().expect("open state");
        let mut handles = Vec::new();
        for _ in 0..MAX_CACHED_QUERIES {
            handles.push(open_default_query(&state));
        }
        assert_eq!(state.write_queries().len(), MAX_CACHED_QUERIES);

        // Touch the oldest handle so it becomes the most recently used one.
        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle: handles[0],
            offset: 0,
            limit: 1,
        })) {
            RpcResponse::Window(_) => {}
            other => panic!("expected Window, got {other:?}"),
        }

        let newest = open_default_query(&state);
        assert_eq!(state.write_queries().len(), MAX_CACHED_QUERIES);

        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle: handles[0],
            offset: 0,
            limit: 1,
        })) {
            RpcResponse::Window(_) => {}
            other => panic!("recently used handle was evicted: {other:?}"),
        }
        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle: handles[1],
            offset: 0,
            limit: 1,
        })) {
            RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("expected Error for evicted handle, got {other:?}"),
        }
        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle: newest,
            offset: 0,
            limit: 1,
        })) {
            RpcResponse::Window(_) => {}
            other => panic!("newest handle should be cached: {other:?}"),
        }
    }

    #[test]
    fn fetch_thumbs_reads_the_configured_tier_store() {
        let cache = tempfile::tempdir().expect("thumb cache dir");
        let store = Arc::new(ShardedThumbStore::new(cache.path(), 8 * 1024 * 1024));
        store
            .put_thumb(ItemId(1), ThumbTier::T1Grid, b"webp-bytes")
            .expect("seed t1 thumbnail");
        let (_library, state) = adopted_state();
        let state = state.with_thumb_store(store);

        match state.handle_rpc(RpcRequest::FetchThumbs(ThumbRequest {
            tier: ThumbTier::T1Grid,
            item_ids: vec![ItemId(1), ItemId(2), ItemId(404)],
        })) {
            RpcResponse::Thumbs(frame) => {
                assert_eq!(frame.tier, ThumbTier::T1Grid);
                assert_eq!(frame.entries.len(), 1);
                let entry = &frame.entries[0];
                assert_eq!(entry.item_id, ItemId(1));
                assert_eq!(entry.mime, WEBP_MIME);
                // 800x600 fitted into the 256px `T1` grid.
                assert_eq!((entry.width, entry.height), (256, 192));
                assert_eq!(entry.bytes, b"webp-bytes".to_vec());
            }
            other => panic!("expected Thumbs, got {other:?}"),
        }
    }

    mod readoption {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../phoenix-eagle/tests/support/readoption.rs"
        ));
    }

    #[test]
    fn re_adopt_preserves_local_relations() {
        readoption::exercise(|path, root| {
            DaemonState::open(path)
                .unwrap()
                .adopt_eagle_library(root)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
    }

    #[test]
    fn re_adopting_preserves_phoenix_only_item_state() {
        let (library, state) = adopted_state();

        let change_set = ChangeSet {
            id: ChangeSetId(21),
            summary: "local edits".into(),
            actor: "user".into(),
            created_at_ms: 20_000,
            state: ChangeSetState::Proposed,
            ops: vec![
                ChangeOp::SetFavourite {
                    item_id: ItemId(1),
                    favourite: true,
                },
                ChangeOp::SetSeen {
                    item_id: ItemId(1),
                    seen: true,
                },
                ChangeOp::SetContentRating {
                    item_id: ItemId(1),
                    rating: ContentRating::Suggestive,
                },
                ChangeOp::AddTag {
                    item_id: ItemId(1),
                    tag_id: TagId(2),
                    suggested: false,
                    provenance: Provenance {
                        source: "user".into(),
                        updated_at_ms: 20_000,
                        confidence_bps: None,
                    },
                },
            ],
        };
        match state.handle_rpc(RpcRequest::ApplyChangeSet { change_set }) {
            RpcResponse::ChangeSetApplied { .. } => {}
            other => panic!("expected ChangeSetApplied, got {other:?}"),
        }
        {
            let db = state.lock_db().expect("lock db");
            db.conn()
                .execute(
                    "UPDATE items SET thumbhash = ?1 WHERE id = 1",
                    [vec![7_u8, 8, 9]],
                )
                .expect("seed thumbhash");
        }

        state
            .adopt_eagle_library(library.path())
            .expect("re-adopt library");

        let item = item_row(&state, ItemId(1));
        assert!(item.favourite);
        assert!(item.seen);
        assert_eq!(item.content_rating, ContentRating::Suggestive);
        assert_eq!(item.thumbhash, Some(vec![7, 8, 9]));
        // Eagle-owned fields still come from the library.
        assert_eq!(item.name, "白猫メイド");
        assert_eq!(item.rating, 3);
        // Locally added `dog` survives next to Eagle's `cat`, with both provenances intact.
        let tags: Vec<TagId> = item.tags.iter().map(|a| a.tag_id).collect();
        assert_eq!(tags, vec![TagId(1), TagId(2)]);
        assert_eq!(item.tags[0].provenance.source, "eagle-import");
        assert_eq!(item.tags[1].provenance.source, "user");

        let index = state.read_index();
        assert!(index.bitmaps.favourites.contains(1));
        assert!(index.bitmaps.by_tag[&TagId(2)].contains(1));
    }

    #[test]
    fn re_adopting_keeps_perceptual_hashes_with_the_top_bit_set() {
        let (library, state) = adopted_state();
        let hash: u64 = 0xF000_0000_0000_0001;
        {
            let db = state.lock_db().expect("lock db");
            db.conn()
                .execute("UPDATE items SET phash = ?1 WHERE id = 1", [hash as i64])
                .expect("seed phash");
        }
        state
            .adopt_eagle_library(library.path())
            .expect("re-adopt library");
        assert_eq!(item_row(&state, ItemId(1)).phash, Some(hash));
    }

    #[test]
    fn re_adopting_moves_existing_tags_between_groups() {
        let (library, state) = adopted_state();
        write_file(
            &library.path().join("metadata.json"),
            r##"{
                "folders": [
                    {
                        "id": "FOLDERROOT01",
                        "name": "Root",
                        "children": [{ "id": "FOLDERSUB002", "name": "Sub" }]
                    }
                ],
                "tagsGroups": [
                    { "id": "GROUPGRP0001", "name": "Genre", "tags": ["dog"], "color": "#ff0000" },
                    { "id": "GROUPGRP0002", "name": "Species", "tags": ["cat"], "color": "#00ff00" }
                ]
            }"##,
        );

        state
            .adopt_eagle_library(library.path())
            .expect("re-adopt library");

        let tags = {
            let db = state.lock_db().expect("lock db");
            db.list_tags().expect("tags")
        };
        let cat = tags.iter().find(|tag| tag.name == "cat").expect("cat tag");
        let dog = tags.iter().find(|tag| tag.name == "dog").expect("dog tag");
        assert_eq!(cat.group_id, Some(TagGroupId(2)));
        assert_eq!(dog.group_id, Some(TagGroupId(1)));
    }

    #[test]
    fn text_search_honours_include_trashed() {
        let (_library, state) = adopted_state();
        let change_set = ChangeSet {
            id: ChangeSetId(31),
            summary: "trash".into(),
            actor: "user".into(),
            created_at_ms: 30_000,
            state: ChangeSetState::Proposed,
            ops: vec![ChangeOp::MoveToTrash { item_id: ItemId(1) }],
        };
        match state.handle_rpc(RpcRequest::ApplyChangeSet { change_set }) {
            RpcResponse::ChangeSetApplied { .. } => {}
            other => panic!("expected ChangeSetApplied, got {other:?}"),
        }

        let live = Query {
            filter: Filter {
                text_query: Some("白猫メ".into()),
                ..Filter::default()
            },
            ..Query::default()
        };
        match state.handle_rpc(RpcRequest::OpenQuery { query: live }) {
            RpcResponse::QueryOpened { total_count, .. } => assert_eq!(total_count, 0),
            other => panic!("expected QueryOpened, got {other:?}"),
        }

        let with_trash = Query {
            filter: Filter {
                text_query: Some("白猫メ".into()),
                include_trashed: true,
                ..Filter::default()
            },
            ..Query::default()
        };
        let handle = match state.handle_rpc(RpcRequest::OpenQuery { query: with_trash }) {
            RpcResponse::QueryOpened {
                handle,
                total_count,
                ..
            } => {
                assert_eq!(total_count, 1);
                handle
            }
            other => panic!("expected QueryOpened, got {other:?}"),
        };
        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle,
            offset: 0,
            limit: 10,
        })) {
            RpcResponse::Window(window) => {
                assert_eq!(window.items.len(), 1);
                assert_eq!(window.items[0].id, ItemId(1));
            }
            other => panic!("expected Window, got {other:?}"),
        }
    }

    #[test]
    fn concurrent_apply_and_hydrate_never_desynchronize_the_epochs() {
        let (_library, state) = adopted_state();
        let state = Arc::new(state);
        let writer = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                for step in 0..10 {
                    let change_set = ChangeSet {
                        id: ChangeSetId(100 + step),
                        summary: "concurrent rating".into(),
                        actor: "user".into(),
                        created_at_ms: 10_000 + step as i64,
                        state: ChangeSetState::Proposed,
                        ops: vec![ChangeOp::SetRating {
                            item_id: ItemId(1),
                            rating: (step % 6) as u8,
                        }],
                    };
                    match state.handle_rpc(RpcRequest::ApplyChangeSet { change_set }) {
                        RpcResponse::ChangeSetApplied { .. } => {}
                        other => panic!("expected ChangeSetApplied, got {other:?}"),
                    }
                }
            })
        };
        let rebuilder = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                for _ in 0..5 {
                    state.hydrate_index().expect("hydrate");
                }
            })
        };
        writer.join().expect("writer thread");
        rebuilder.join().expect("rebuilder thread");

        let persisted = item_row(&state, ItemId(1)).rating;
        let index = state.read_index();
        assert_eq!(index.epoch, state.current_epoch());
        assert_eq!(index.columns.rating[1], persisted);
    }

    #[test]
    fn hydrate_index_rebuilds_from_db_and_drops_stale_queries() {
        let state = DaemonState::open_in_memory().expect("open state");
        {
            let mut db = state.lock_db().expect("lock db");
            db.upsert_folders_batch(&[Folder {
                id: FolderId(1),
                eagle_id: Some(EagleId("FOLDER000001".into())),
                parent_id: None,
                name: "Inbox".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            }])
            .expect("seed folder");
            let items: Vec<Item> = [("one", 1), ("two", 2)]
                .into_iter()
                .map(|(name, id)| Item {
                    id: ItemId(id),
                    eagle_id: EagleId(format!("ITEM{id:07}")),
                    name: name.into(),
                    ext: "jpg".into(),
                    kind: MediaKind::Image,
                    size_bytes: 10,
                    width: 1,
                    height: 1,
                    duration_ms: None,
                    created_at_ms: i64::from(id),
                    modified_at_ms: i64::from(id),
                    rating: 0,
                    content_rating: ContentRating::Unrated,
                    favourite: false,
                    seen: false,
                    trashed_at_ms: None,
                    url: None,
                    annotation: None,
                    blake3_hash: None,
                    phash: None,
                    thumbhash: None,
                    folders: vec![FolderId(1)],
                    tags: Vec::new(),
                    palettes: Vec::new(),
                    eagle_extra_json: None,
                })
                .collect();
            db.upsert_items_batch(&items).expect("seed items");
        }

        let stale = open_default_query(&state);
        let loaded = state.hydrate_index().expect("hydrate");
        assert_eq!(loaded, 2);
        assert_eq!(state.read_index().columns.len(), 3);
        assert_eq!(state.read_index().epoch, state.current_epoch());
        assert!(state.write_queries().is_empty());
        match state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
            handle: stale,
            offset: 0,
            limit: 10,
        })) {
            RpcResponse::Error { code, .. } => assert_eq!(code, "not_found"),
            other => panic!("expected Error for cleared handle, got {other:?}"),
        }
    }

    fn adopted_file_state() -> (TempDir, TempDir, DaemonState) {
        let library = synthetic_library();
        let data = tempfile::tempdir().expect("data dir");
        let db_path = data.path().join("phoenix.db");
        let state = DaemonState::open(&db_path).expect("open file state");
        state
            .adopt_eagle_library(library.path())
            .expect("adopt library");
        assert_eq!(state.reader_count(), READER_CONNECTIONS);
        (library, data, state)
    }

    #[test]
    fn read_only_rpcs_do_not_block_on_the_writer_mutex() {
        let (_library, _data, state) = adopted_file_state();
        let cache = tempfile::tempdir().expect("thumb cache dir");
        let store = Arc::new(ShardedThumbStore::new(cache.path(), 8 * 1024 * 1024));
        store
            .put_thumb(ItemId(1), ThumbTier::T1Grid, b"webp-t1")
            .expect("seed t1 thumb");
        {
            let db = state.lock_db().expect("lock db");
            db.conn()
                .execute(
                    "UPDATE items SET thumbhash = ?1 WHERE id = 1",
                    [vec![1_u8, 2, 3, 4]],
                )
                .expect("seed thumbhash");
        }
        let state = state.with_thumb_store(store);
        let handle = open_default_query(&state);

        // Hold the writer mutex for the entire duration of the read-only RPC burst; any handler
        // that falls back to `lock_db()` would deadlock until timeout.
        let writer_guard = state.lock_db().expect("hold writer mutex");
        let state_bg = state.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let stats = state_bg.handle_rpc(RpcRequest::GetStats);
            let item = state_bg.handle_rpc(RpcRequest::GetItem { id: ItemId(1) });
            let folders = state_bg.handle_rpc(RpcRequest::ListFolders);
            let folder = state_bg.handle_rpc(RpcRequest::GetFolder { id: FolderId(2) });
            let tags = state_bg.handle_rpc(RpcRequest::ListTags);
            let tag_groups = state_bg.handle_rpc(RpcRequest::ListTagGroups);
            let window = state_bg.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
                handle,
                offset: 0,
                limit: 10,
            }));
            let t0 = state_bg.handle_rpc(RpcRequest::FetchThumbs(ThumbRequest {
                tier: ThumbTier::T0ThumbHash,
                item_ids: vec![ItemId(1), ItemId(2), ItemId(404)],
            }));
            let t1 = state_bg.handle_rpc(RpcRequest::FetchThumbs(ThumbRequest {
                tier: ThumbTier::T1Grid,
                item_ids: vec![ItemId(1), ItemId(2), ItemId(404)],
            }));
            tx.send((
                stats, item, folders, folder, tags, tag_groups, window, t0, t1,
            ))
            .expect("send results");
        });

        let (stats, item, folders, folder, tags, tag_groups, window, t0, t1) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("read-only RPCs completed while writer mutex was held");
        drop(writer_guard);
        worker.join().expect("worker joined");

        match stats {
            RpcResponse::Stats(s) => {
                assert_eq!(s.total_items, 2);
                assert_eq!(s.total_folders, 2);
                assert_eq!(s.total_tags, 2);
                assert_eq!(s.total_bytes, 2048 + 1024);
                assert_eq!(s.pending_ai_jobs, 0);
            }
            other => panic!("expected Stats, got {other:?}"),
        }
        match item {
            RpcResponse::Item(i) => assert_eq!(i.name, "白猫メイド"),
            other => panic!("expected Item, got {other:?}"),
        }
        match folders {
            RpcResponse::Folders(f) => assert_eq!(f.len(), 2),
            other => panic!("expected Folders, got {other:?}"),
        }
        match folder {
            RpcResponse::Folder(f) => assert_eq!(f.name, "Sub"),
            other => panic!("expected Folder, got {other:?}"),
        }
        match tags {
            RpcResponse::Tags(t) => assert_eq!(t.len(), 2),
            other => panic!("expected Tags, got {other:?}"),
        }
        match tag_groups {
            RpcResponse::TagGroups(g) => assert_eq!(g.len(), 1),
            other => panic!("expected TagGroups, got {other:?}"),
        }
        match window {
            RpcResponse::Window(w) => {
                assert_eq!(w.items.len(), 2);
                assert_eq!(w.items[0].id, ItemId(1));
                assert_eq!(w.items[0].thumbhash, Some(vec![1, 2, 3, 4]));
                assert_eq!(w.items[0].folders, vec![FolderId(1)]);
                assert_eq!(w.items[0].palettes.len(), 1);
                assert_eq!(w.items[1].id, ItemId(2));
            }
            other => panic!("expected Window, got {other:?}"),
        }
        match t0 {
            RpcResponse::Thumbs(frame) => {
                assert_eq!(frame.entries.len(), 1);
                assert_eq!(frame.entries[0].item_id, ItemId(1));
                assert_eq!(frame.entries[0].mime, THUMBHASH_MIME);
                assert_eq!(
                    (frame.entries[0].width, frame.entries[0].height),
                    (800, 600)
                );
                assert_eq!(frame.entries[0].bytes, vec![1, 2, 3, 4]);
            }
            other => panic!("expected T0 Thumbs, got {other:?}"),
        }
        match t1 {
            RpcResponse::Thumbs(frame) => {
                assert_eq!(frame.entries.len(), 1);
                assert_eq!(frame.entries[0].item_id, ItemId(1));
                assert_eq!(frame.entries[0].mime, WEBP_MIME);
                assert_eq!(
                    (frame.entries[0].width, frame.entries[0].height),
                    (256, 192)
                );
                assert_eq!(frame.entries[0].bytes, b"webp-t1".to_vec());
            }
            other => panic!("expected T1 Thumbs, got {other:?}"),
        }
    }

    #[test]
    fn stats_returns_scalar_counts_on_empty_items_trashed_items_and_pending_jobs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("stats.db");
        let state = DaemonState::open(&db_path).expect("open db");
        {
            let mut db = state.lock_db().expect("lock db");
            db.upsert_folders_batch(&[Folder {
                id: FolderId(1),
                eagle_id: None,
                parent_id: None,
                name: "Inbox".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            }])
            .expect("folder");
            db.upsert_tag(&Tag {
                id: TagId(0),
                name: "cat".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("tag");
        }

        // Empty `items` table must still report non-zero folder and tag counts.
        match state.handle_rpc(RpcRequest::GetStats) {
            RpcResponse::Stats(s) => {
                assert_eq!(s.total_items, 0);
                assert_eq!(s.total_folders, 1);
                assert_eq!(s.total_tags, 1);
                assert_eq!(s.total_bytes, 0);
                assert_eq!(s.pending_ai_jobs, 0);
            }
            other => panic!("expected Stats, got {other:?}"),
        }

        {
            let mut db = state.lock_db().expect("lock db");
            let make_item = |id: u32, size_bytes: u64, trashed: Option<i64>| Item {
                id: ItemId(id),
                eagle_id: EagleId(format!("S{id:07}")),
                name: format!("item-{id}"),
                ext: "jpg".into(),
                kind: MediaKind::Image,
                size_bytes,
                width: 10,
                height: 10,
                duration_ms: None,
                created_at_ms: 1,
                modified_at_ms: 1,
                rating: 0,
                content_rating: ContentRating::Unrated,
                favourite: false,
                seen: false,
                trashed_at_ms: trashed,
                url: None,
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: Vec::new(),
                tags: Vec::new(),
                palettes: Vec::new(),
                eagle_extra_json: None,
            };
            db.upsert_items_batch(&[make_item(1, 500, None), make_item(2, 750, Some(999))])
                .expect("items");
            db.conn()
                .execute_batch(
                    "INSERT INTO ai_jobs (item_id, job_kind, model_id, status, created_at_ms, updated_at_ms)
                     VALUES (1, 'tag', 'm1', 'pending', 1, 1),
                            (1, 'embed', 'm2', 'done', 1, 1);",
                )
                .expect("ai_jobs");
        }

        match state.handle_rpc(RpcRequest::GetStats) {
            RpcResponse::Stats(s) => {
                assert_eq!(s.total_items, 1);
                assert_eq!(s.total_folders, 1);
                assert_eq!(s.total_tags, 1);
                assert_eq!(s.total_bytes, 500);
                assert_eq!(s.pending_ai_jobs, 1);
            }
            other => panic!("expected Stats, got {other:?}"),
        }
    }

    #[test]
    fn rebuild_index_allows_concurrent_writes_during_scan_and_retries_cleanly() {
        let (_library, _data, state) = adopted_file_state();
        let (scan_started_tx, scan_started_rx) = mpsc::channel();
        let (write_done_tx, write_done_rx) = mpsc::channel();
        let attempts = Arc::new(AtomicUsize::new(0));

        let state_writer = state.clone();
        let writer = std::thread::spawn(move || {
            scan_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("rebuild started WAL reader scan");
            let change_set = ChangeSet {
                id: ChangeSetId(501),
                summary: "concurrent write during rebuild".into(),
                actor: "user".into(),
                created_at_ms: 40_000,
                state: ChangeSetState::Proposed,
                ops: vec![
                    ChangeOp::SetRating {
                        item_id: ItemId(1),
                        rating: 5,
                    },
                    ChangeOp::SetFavourite {
                        item_id: ItemId(1),
                        favourite: true,
                    },
                ],
            };
            match state_writer.handle_rpc(RpcRequest::ApplyChangeSet { change_set }) {
                RpcResponse::ChangeSetApplied { .. } => {}
                other => panic!("expected ChangeSetApplied during rebuild scan, got {other:?}"),
            }
            write_done_tx.send(()).expect("signal write done");
        });

        let attempts_hook = Arc::clone(&attempts);
        let write_done_rx = Mutex::new(write_done_rx);
        let (loaded, epoch) = state
            .rebuild_index_inner(Some(&move |attempt| {
                attempts_hook.fetch_add(1, Ordering::AcqRel);
                if attempt == 0 {
                    scan_started_tx.send(()).expect("signal scan started");
                    write_done_rx
                        .lock()
                        .expect("rx lock")
                        .recv_timeout(Duration::from_secs(5))
                        .expect("writer committed without being blocked by rebuild scan");
                }
            }))
            .expect("rebuild converges");

        writer.join().expect("writer joined");
        assert_eq!(loaded, 2);
        assert!(
            attempts.load(Ordering::Acquire) >= 2,
            "first lock-free scan saw stale epoch and retried"
        );
        let index = state.read_index();
        assert_eq!(index.epoch, epoch);
        assert_eq!(index.epoch, state.current_epoch());
        assert_eq!(index.columns.rating[1], 5);
        assert!(index.bitmaps.favourites.contains(1));
    }

    #[test]
    fn rebuild_index_falls_back_to_serialized_pass_after_retry_cap() {
        let (_library, _data, state) = adopted_file_state();
        let lock_free_attempts = Arc::new(AtomicUsize::new(0));
        let attempts_hook = Arc::clone(&lock_free_attempts);
        let state_for_hook = state.clone();

        let (loaded, epoch) = state
            .rebuild_index_inner(Some(&move |attempt| {
                attempts_hook.fetch_add(1, Ordering::AcqRel);
                let change_set = ChangeSet {
                    id: ChangeSetId(600 + attempt as u64),
                    summary: "force retry".into(),
                    actor: "user".into(),
                    created_at_ms: 50_000 + attempt as i64,
                    state: ChangeSetState::Proposed,
                    ops: vec![ChangeOp::SetRating {
                        item_id: ItemId(1),
                        rating: (attempt + 1) as u8,
                    }],
                };
                match state_for_hook.handle_rpc(RpcRequest::ApplyChangeSet { change_set }) {
                    RpcResponse::ChangeSetApplied { .. } => {}
                    other => panic!("expected ChangeSetApplied, got {other:?}"),
                }
            }))
            .expect("serialized fallback converges");

        assert_eq!(loaded, 2);
        assert_eq!(
            lock_free_attempts.load(Ordering::Acquire),
            MAX_LOCK_FREE_ATTEMPTS
        );
        let index = state.read_index();
        assert_eq!(index.epoch, epoch);
        assert_eq!(index.epoch, state.current_epoch());
        assert_eq!(index.columns.rating[1], MAX_LOCK_FREE_ATTEMPTS as u8);
    }

    #[test]
    fn streaming_index_hydration_matches_full_item_build() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("parity.db");
        let state = DaemonState::open_lazy(&db_path).expect("open lazy");

        let folders = vec![
            Folder {
                id: FolderId(1),
                eagle_id: Some(EagleId("F1".into())),
                parent_id: None,
                name: "Root".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            },
            Folder {
                id: FolderId(2),
                eagle_id: Some(EagleId("F2".into())),
                parent_id: Some(FolderId(1)),
                name: "Child".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            },
            Folder {
                id: FolderId(3),
                eagle_id: Some(EagleId("F3".into())),
                parent_id: Some(FolderId(2)),
                name: "Leaf".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            },
        ];

        let tag_assign = |tag_id: u32, suggested: bool| TagAssignment {
            tag_id: TagId(tag_id),
            suggested,
            provenance: Provenance {
                source: "test".into(),
                updated_at_ms: 100,
                confidence_bps: Some(9000),
            },
        };

        let items = vec![
            Item {
                id: ItemId(1),
                eagle_id: EagleId("I1".into()),
                name: "CAFÉ".into(),
                ext: ".PNG".into(),
                kind: MediaKind::Image,
                size_bytes: 1_000,
                width: 800,
                height: 600,
                duration_ms: None,
                created_at_ms: 10,
                modified_at_ms: 50,
                rating: 4,
                content_rating: ContentRating::Safe,
                favourite: true,
                seen: false,
                trashed_at_ms: None,
                url: Some("https://example.com/1".into()),
                annotation: Some("ignored by index".into()),
                blake3_hash: Some([7; 32]),
                phash: Some(42),
                thumbhash: Some(vec![1, 2, 3]),
                folders: vec![FolderId(3)],
                tags: vec![tag_assign(1, false), tag_assign(2, true)],
                palettes: vec![
                    ColorSwatch {
                        r: 10,
                        g: 20,
                        b: 30,
                        ratio: 0.5,
                        oklab_bin: 11,
                    },
                    ColorSwatch {
                        r: 40,
                        g: 50,
                        b: 60,
                        ratio: 0.5,
                        oklab_bin: 22,
                    },
                ],
                eagle_extra_json: Some("{\"k\":1}".into()),
            },
            Item {
                id: ItemId(4),
                eagle_id: EagleId("I4".into()),
                name: "Clip".into(),
                ext: "mp4".into(),
                kind: MediaKind::Video,
                size_bytes: 9_000,
                width: 1920,
                height: 1080,
                duration_ms: Some(45_000),
                created_at_ms: 20,
                modified_at_ms: 40,
                rating: 5,
                content_rating: ContentRating::Explicit,
                favourite: false,
                seen: true,
                trashed_at_ms: Some(999),
                url: None,
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: vec![FolderId(1), FolderId(2)],
                tags: vec![tag_assign(1, true)],
                palettes: vec![ColorSwatch {
                    r: 200,
                    g: 100,
                    b: 50,
                    ratio: 0.8,
                    oklab_bin: 33,
                }],
                eagle_extra_json: None,
            },
        ];

        {
            let mut db = state.lock_db().expect("lock db");
            db.upsert_folders_batch(&folders).expect("folders");
            db.upsert_tag(&Tag {
                id: TagId(0),
                name: "one".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("tag 1");
            db.upsert_tag(&Tag {
                id: TagId(0),
                name: "two".into(),
                group_id: None,
                parent_id: None,
            })
            .expect("tag 2");
            db.upsert_items_batch(&items).expect("items");
        }

        let loaded = state.hydrate_index().expect("hydrate");
        assert_eq!(loaded, 2);

        let expected = LibraryIndex::build_from_items(&items, &folders);
        let actual = state.read_index();

        assert_eq!(actual.columns.name_lower, expected.columns.name_lower);
        assert_eq!(actual.columns.created_at_ms, expected.columns.created_at_ms);
        assert_eq!(
            actual.columns.modified_at_ms,
            expected.columns.modified_at_ms
        );
        assert_eq!(actual.columns.size_bytes, expected.columns.size_bytes);
        assert_eq!(actual.columns.width, expected.columns.width);
        assert_eq!(actual.columns.height, expected.columns.height);
        assert_eq!(actual.columns.rating, expected.columns.rating);
        assert_eq!(actual.columns.kind, expected.columns.kind);
        assert_eq!(
            actual.columns.content_rating,
            expected.columns.content_rating
        );
        assert_eq!(actual.columns.favourite, expected.columns.favourite);
        assert_eq!(actual.columns.seen, expected.columns.seen);
        assert_eq!(actual.columns.trashed, expected.columns.trashed);

        assert_eq!(actual.bitmaps.all_active, expected.bitmaps.all_active);
        assert_eq!(actual.bitmaps.trashed, expected.bitmaps.trashed);
        assert_eq!(actual.bitmaps.favourites, expected.bitmaps.favourites);
        assert_eq!(actual.bitmaps.unseen, expected.bitmaps.unseen);
        assert_eq!(
            actual.bitmaps.by_folder_direct,
            expected.bitmaps.by_folder_direct
        );
        assert_eq!(
            actual.bitmaps.by_folder_recursive,
            expected.bitmaps.by_folder_recursive
        );
        assert_eq!(actual.bitmaps.by_tag, expected.bitmaps.by_tag);
        assert_eq!(actual.bitmaps.tagged, expected.bitmaps.tagged);
        assert_eq!(
            actual.bitmaps.by_suggested_tag,
            expected.bitmaps.by_suggested_tag
        );
        assert_eq!(actual.bitmaps.by_kind, expected.bitmaps.by_kind);
        assert_eq!(
            actual.bitmaps.by_content_rating,
            expected.bitmaps.by_content_rating
        );
        assert_eq!(actual.bitmaps.by_ext, expected.bitmaps.by_ext);
        assert_eq!(actual.bitmaps.by_oklab_bin, expected.bitmaps.by_oklab_bin);
        assert_eq!(actual.bitmaps.by_rating, expected.bitmaps.by_rating);

        assert_eq!(
            actual.orders.by_created_desc,
            expected.orders.by_created_desc
        );
        assert_eq!(
            actual.orders.by_modified_desc,
            expected.orders.by_modified_desc
        );
        assert_eq!(actual.orders.by_size_desc, expected.orders.by_size_desc);
        assert_eq!(actual.orders.by_rating_desc, expected.orders.by_rating_desc);
        assert_eq!(actual.orders.by_name_asc, expected.orders.by_name_asc);
    }

    #[test]
    fn index_scan_queries_use_covering_indexes_without_temp_btrees() {
        let state = DaemonState::open_in_memory().expect("open state");
        let db = state.lock_db().expect("lock db");
        let explain = |sql: &str| -> Vec<String> {
            let mut stmt = db
                .conn()
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare plan");
            stmt.query_map([], |row| row.get::<_, String>(3))
                .expect("plan rows")
                .collect::<std::result::Result<Vec<_>, _>>()
                .expect("collect plan")
        };

        for (label, sql) in [
            ("folders", INDEX_FOLDERS_SQL),
            ("items", INDEX_ITEMS_SQL),
            ("item_folders", INDEX_ITEM_FOLDERS_SQL),
            ("item_tags", INDEX_ITEM_TAGS_SQL),
            ("item_palettes", INDEX_ITEM_PALETTES_SQL),
        ] {
            let plan = explain(sql);
            assert!(
                !plan.iter().any(|d| d.contains("USE TEMP B-TREE")),
                "{label} required temp B-tree sort: {plan:?}"
            );
        }

        let folder_plan = explain(INDEX_ITEM_FOLDERS_SQL);
        assert!(
            folder_plan
                .iter()
                .any(|d| d.contains("COVERING INDEX idx_item_folders_folder")),
            "expected covering index for item_folders: {folder_plan:?}"
        );

        let tag_plan = explain(INDEX_ITEM_TAGS_SQL);
        assert!(
            tag_plan
                .iter()
                .any(|d| d.contains("COVERING INDEX idx_item_tags_tag")),
            "expected covering index for item_tags: {tag_plan:?}"
        );
    }

    #[test]
    fn file_backed_concurrent_writes_reads_and_rebuilds_stay_consistent() {
        let (_library, _data, state) = adopted_file_state();
        let state = Arc::new(state);
        let handle = open_default_query(&state);

        let writer = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                for step in 0..15 {
                    let change_set = ChangeSet {
                        id: ChangeSetId(700 + step),
                        summary: "file-backed write".into(),
                        actor: "user".into(),
                        created_at_ms: 60_000 + step as i64,
                        state: ChangeSetState::Proposed,
                        ops: vec![ChangeOp::SetRating {
                            item_id: ItemId(1),
                            rating: (step % 6) as u8,
                        }],
                    };
                    match state.handle_rpc(RpcRequest::ApplyChangeSet { change_set }) {
                        RpcResponse::ChangeSetApplied { .. } => {}
                        other => panic!("expected ChangeSetApplied, got {other:?}"),
                    }
                }
            })
        };
        let reader = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                for _ in 0..15 {
                    assert!(matches!(
                        state.handle_rpc(RpcRequest::GetStats),
                        RpcResponse::Stats(_)
                    ));
                    assert!(matches!(
                        state.handle_rpc(RpcRequest::FetchThumbs(ThumbRequest {
                            tier: ThumbTier::T0ThumbHash,
                            item_ids: vec![ItemId(1), ItemId(2)],
                        })),
                        RpcResponse::Thumbs(_)
                    ));
                    assert!(matches!(
                        state.handle_rpc(RpcRequest::OpenQuery {
                            query: Query {
                                filter: Filter {
                                    text_query: Some("白猫メ".into()),
                                    ..Filter::default()
                                },
                                ..Query::default()
                            },
                        }),
                        RpcResponse::QueryOpened { total_count: 1, .. }
                    ));
                    // `handle` may be cleared by a concurrent `hydrate_index`, so NotFound is OK.
                    let _ = state.handle_rpc(RpcRequest::FetchWindow(WindowRequest {
                        handle,
                        offset: 0,
                        limit: 10,
                    }));
                }
            })
        };
        let rebuilder = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                for _ in 0..8 {
                    state.hydrate_index().expect("hydrate");
                }
            })
        };

        writer.join().expect("writer joined");
        reader.join().expect("reader joined");
        rebuilder.join().expect("rebuilder joined");

        let persisted = item_row(&state, ItemId(1)).rating;
        let index = state.read_index();
        assert_eq!(index.epoch, state.current_epoch());
        assert_eq!(index.columns.rating[1], persisted);
    }

    #[test]
    fn pdf_info_cache_evicts_least_recently_used() {
        let mut cache = PdfInfoCache::with_max_entries(2);
        cache.insert("a".into(), 3);
        cache.insert("b".into(), 5);
        // Touching "a" promotes it to MRU so "b" becomes the eviction candidate.
        assert_eq!(cache.get("a"), Some(3));
        cache.insert("c".into(), 7);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("b"), None);
        assert_eq!(cache.get("a"), Some(3));
        assert_eq!(cache.get("c"), Some(7));

        // Updating an existing key promotes it without increasing len.
        cache.insert("a".into(), 4);
        assert_eq!(cache.len(), 2);
        cache.insert("d".into(), 9);
        assert_eq!(cache.get("c"), None);
        assert_eq!(cache.get("a"), Some(4));
        assert_eq!(cache.get("d"), Some(9));
    }

    #[test]
    fn pdf_page_cache_enforces_lru_byte_budget_oversized_skip_and_replace_accounting() {
        let page = |len: usize, fill: u8| CachedPdfPage {
            mime: "image/png",
            bytes: Arc::from(vec![fill; len]),
        };

        // Entry-count LRU eviction + zero-copy Arc sharing on hit.
        let mut by_count = PdfPageCache::with_limits(2, 1024);
        let a_entry = page(100, 1);
        let a_ptr = Arc::clone(&a_entry.bytes);
        by_count.insert("a".into(), a_entry);
        by_count.insert("b".into(), page(100, 2));
        let hit = by_count.get("a").expect("hit a");
        assert!(Arc::ptr_eq(&hit.bytes, &a_ptr));
        by_count.insert("c".into(), page(100, 3));
        assert_eq!(by_count.len(), 2);
        assert_eq!(by_count.total_bytes(), 200);
        assert!(by_count.get("b").is_none());
        assert!(by_count.get("a").is_some());
        assert!(by_count.get("c").is_some());

        // Byte-budget LRU eviction, oversized skip, and accurate total_bytes on replace.
        let mut by_bytes = PdfPageCache::with_limits(10, 250);
        by_bytes.insert("a".into(), page(100, 1));
        by_bytes.insert("b".into(), page(100, 2));
        assert!(by_bytes.get("a").is_some()); // "a" becomes MRU, "b" is LRU
        by_bytes.insert("c".into(), page(100, 3));
        assert!(
            by_bytes.get("b").is_none(),
            "LRU entry evicted for byte budget"
        );
        assert_eq!(by_bytes.total_bytes(), 200);

        // Oversized entry is skipped without disturbing existing entries.
        by_bytes.insert("huge".into(), page(251, 9));
        assert!(by_bytes.get("huge").is_none());
        assert_eq!(by_bytes.len(), 2);
        assert_eq!(by_bytes.total_bytes(), 200);

        // Replacing an existing entry adjusts total_bytes accurately (shrink and grow).
        by_bytes.insert("a".into(), page(40, 4));
        assert_eq!(by_bytes.len(), 2);
        assert_eq!(by_bytes.total_bytes(), 140);
        by_bytes.insert("a".into(), page(150, 5));
        assert_eq!(by_bytes.len(), 2);
        assert_eq!(by_bytes.total_bytes(), 250);
    }

    #[test]
    fn svg_thumb_cache_enforces_lru_byte_budget_and_replace_accounting() {
        let mut cache = SvgThumbCache::with_limits(2, 200);
        let mk = |len: usize, fill: u8| CachedRender {
            mime: "image/webp",
            bytes: Arc::from(vec![fill; len]),
        };
        let first = mk(80, 1);
        let first_ptr = Arc::clone(&first.bytes);
        cache.insert("k1".into(), first);
        cache.insert("k2".into(), mk(80, 2));
        let hit = cache.get("k1").expect("k1 cached");
        assert!(Arc::ptr_eq(&hit.bytes, &first_ptr));
        cache.insert("k3".into(), mk(80, 3));
        assert!(cache.get("k2").is_none());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 160);

        cache.insert("oversized".into(), mk(201, 9));
        assert!(cache.get("oversized").is_none());
        assert_eq!(cache.total_bytes(), 160);

        cache.insert("k1".into(), mk(30, 4));
        assert_eq!(cache.total_bytes(), 110);
    }

    #[test]
    fn incremental_daemon_tag_hierarchy_updates_match_full_rebuild() {
        use phoenix_core::{ContentRating, EagleId, MediaKind, Provenance, TagAssignment};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let mut db = PhoenixDb::open(&db_path).unwrap();
        let items: Vec<Item> = (1..=6u32)
            .map(|i| Item {
                id: ItemId(i),
                eagle_id: EagleId(format!("taginc{i:07}")),
                name: format!("item-{i}"),
                ext: "png".into(),
                kind: MediaKind::Image,
                size_bytes: 100,
                width: 100,
                height: 100,
                duration_ms: None,
                created_at_ms: i64::from(i) * 1000,
                modified_at_ms: i64::from(i) * 1000,
                rating: 0,
                content_rating: ContentRating::Unrated,
                favourite: false,
                seen: true,
                trashed_at_ms: None,
                url: None,
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: vec![],
                tags: vec![],
                palettes: vec![],
                eagle_extra_json: None,
            })
            .collect();
        db.upsert_items_batch(&items).unwrap();
        drop(db);

        let state = DaemonState::open(&db_path).unwrap();
        // Hydrate index so every subsequent tag mutation runs incrementally against it.
        state.ensure_index_hydrated().unwrap();
        assert!(state.is_index_hydrated());

        let assert_parity = |label: &str| {
            let db = state.lock_db().unwrap();
            let links = read_tag_links(&db).expect("read_tag_links");
            let idx = state.read_index();
            let expected =
                phoenix_index::compute_recursive_bitmaps(&links, &idx.bitmaps.by_tag, false);
            assert_eq!(
                idx.bitmaps.by_tag_recursive, expected.recursive,
                "{label}: by_tag_recursive diverged from full rebuild"
            );
            assert_eq!(
                idx.bitmaps.tag_parent_map(),
                &expected.parent,
                "{label}: tag_parent diverged from full rebuild"
            );
            let normalize_children = |m: &HashMap<TagId, Vec<TagId>>| {
                let mut out: HashMap<TagId, Vec<TagId>> = m
                    .iter()
                    .map(|(&k, v)| {
                        let mut sorted = v.clone();
                        sorted.sort_unstable();
                        (k, sorted)
                    })
                    .collect();
                out.retain(|_, v| !v.is_empty());
                out
            };
            assert_eq!(
                normalize_children(idx.bitmaps.tag_children_map()),
                normalize_children(&expected.children),
                "{label}: tag_children diverged from full rebuild"
            );
        };

        // 1. Create root + nested child tags via `create_tags_impl`.
        let root_a =
            crate::tag_api::create_tags_impl(&state, &json!({"name": "root_a"}), None, false)
                .unwrap()["tags"][0]["id"]
                .as_u64()
                .unwrap() as u32;
        let root_b =
            crate::tag_api::create_tags_impl(&state, &json!({"name": "root_b"}), None, false)
                .unwrap()["tags"][0]["id"]
                .as_u64()
                .unwrap() as u32;
        let mid = crate::tag_api::create_tags_impl(
            &state,
            &json!({"name": "mid", "parentId": root_a}),
            None,
            false,
        )
        .unwrap()["tags"][0]["id"]
            .as_u64()
            .unwrap() as u32;
        let leaf = crate::tag_api::create_tags_impl(
            &state,
            &json!({"name": "leaf", "parentId": mid}),
            None,
            false,
        )
        .unwrap()["tags"][0]["id"]
            .as_u64()
            .unwrap() as u32;
        let deep = crate::tag_api::create_tags_impl(
            &state,
            &json!({"name": "deep", "parentId": leaf}),
            None,
            false,
        )
        .unwrap()["tags"][0]["id"]
            .as_u64()
            .unwrap() as u32;
        assert_parity("after create_tags_impl");

        // Assign items to tags through DB + `index_tags_edited`.
        {
            let mut db = state.lock_db().unwrap();
            let assign = |tag_id: u32| TagAssignment {
                tag_id: TagId(tag_id),
                suggested: false,
                provenance: Provenance {
                    source: "test".into(),
                    updated_at_ms: 1,
                    confidence_bps: None,
                },
            };
            db.assign_tag(ItemId(1), &assign(root_a)).unwrap();
            db.assign_tag(ItemId(2), &assign(mid)).unwrap();
            db.assign_tag(ItemId(3), &assign(leaf)).unwrap();
            db.assign_tag(ItemId(4), &assign(deep)).unwrap();
            db.assign_tag(ItemId(5), &assign(root_b)).unwrap();
            state.index_tags_edited(
                &db,
                &[
                    (ItemId(1), vec![TagId(root_a)], vec![]),
                    (ItemId(2), vec![TagId(mid)], vec![]),
                    (ItemId(3), vec![TagId(leaf)], vec![]),
                    (ItemId(4), vec![TagId(deep)], vec![]),
                    (ItemId(5), vec![TagId(root_b)], vec![]),
                ],
                false,
                &[],
                &[],
            );
        }
        assert_parity("after tag assignments");

        // 2. Reparent `mid` (carrying `leaf` -> `deep`) from `root_a` to `root_b`.
        crate::tag_api::set_tag_parent_impl(
            &state,
            &json!({"id": mid, "parentId": root_b}),
            None,
            false,
        )
        .unwrap();
        assert_parity("after reparent mid -> root_b");

        // 3. Batch reparent: promote `deep` to `root_a`, move `mid` to root.
        crate::tag_api::set_tag_parent_impl(
            &state,
            &json!({"tags": [
                {"id": deep, "parentId": root_a},
                {"id": mid, "parentId": null}
            ]}),
            None,
            false,
        )
        .unwrap();
        assert_parity("after batch reparent");

        // 4. Chained delete: delete `mid` (parent of `leaf`) via SQL + `index_tags_edited`.
        {
            let db = state.lock_db().unwrap();
            db.conn()
                .execute(
                    "UPDATE tags SET parent_id = NULL WHERE parent_id = ?1",
                    [mid],
                )
                .unwrap();
            db.conn()
                .execute("DELETE FROM item_tags WHERE tag_id = ?1", [mid])
                .unwrap();
            db.conn()
                .execute("DELETE FROM tags WHERE id = ?1", [mid])
                .unwrap();
            state.index_tags_edited(&db, &[], false, &[], &[TagId(mid)]);
        }
        assert_parity("after deleting mid");
    }
}
