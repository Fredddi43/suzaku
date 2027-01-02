//! Live SQLite + Eagle media library bridge for `phoenix-desktop`.
//!
//! Opens Suzaku's own SQLite database (see [`phoenix_db::layout`]: `<library>/suzaku/suzaku.db`,
//! or a local per-user path, or the legacy `%LOCALAPPDATA%\Phoenix\phoenix.db` when it exists),
//! reads the adopted `library_root` from `schema_meta`, and resolves thumbnails and originals
//! under `<library_root>/images/<eagle_id>.info/` (and Suzaku's own
//! `<data_dir>/uploads/<eagle_id>.info/`). Every user edit (ratings, tags, notes, favourites,
//! renames, folders, trash) writes only to Suzaku's SQLite database. The files Suzaku creates or
//! removes on its own are its copies under `<data_dir>/uploads/` (Import, Empty Trash) and its
//! indexes, all inside the library's `suzaku/` folder; Eagle's own files change only through the
//! explicit Sync to Eagle (`eagle_writeback`).
//!
//! Connections: one writer (`db`) plus two read-only WAL connections, so no read can wait behind
//! an edit and no 1.5 M-row scan can block an edit or a detail read:
//! - `query_conn` serves the interruptible stage queries (first page, full id snapshot, chunk
//!   hydration) and owns the interrupt handle used for supersession;
//! - `aux_conn` serves everything small (bootstrap, selection detail, folder covers, tags).

use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};

use phoenix_core::{
    ColorSwatch, ContentRating, EagleId, Filter, Folder, FolderId, Item, ItemId, MediaKind,
    Provenance, SortDir, SortKey, TagAssignment, TagGroup, TagGroupId, TagId, TagPredicate, now_ms,
};
use phoenix_db::PhoenixDb;
use phoenix_db::tags::TagRepository;
use phoenix_protocol::ItemSummary;
use rayon::prelude::*;
use rusqlite::params;

use crate::fast_catalog::FastCatalog;
use crate::item_store::{Hydrated, QuerySnapshot, scale_dims};
use crate::state::{
    ColorFilterBucket, DuplicateGroup, DuplicateMember, DuplicateReason, FolderDisplayMeta,
    InspectorExtraMeta, OrientationFilter, SmartFolderPreset, TagDisplayInfo,
};

mod actions_support;
pub(crate) mod auto_filing;
mod change_sets;
#[cfg(test)]
pub(crate) use change_sets::change_set_fingerprint;
pub mod eagle_sync;
pub(crate) mod exif_backfill;
mod funscript_links;
mod item_edits;
mod manage;
pub(crate) mod ocr_backfill;
pub(crate) mod originals;
mod phash_backfill;
mod transfer;

pub use actions_support::RenameInfo;
#[cfg(test)]
pub use auto_filing::AutoFilingPreviewItem;
pub use auto_filing::AutoFilingPreviewReport;
pub use manage::{
    Assignment, EmptyTrashPlan, EmptyTrashReport, FolderDeleteMode, FolderSnapshot, ItemEditState,
    LibraryCounts, ReviewedTags, TagSnapshot, TagUnmerge,
};
pub use ocr_backfill::OcrBackfillStatus;
pub(crate) use transfer::ExportRow;
pub use transfer::is_supported_media_file;
pub(crate) use transfer::resolve_export_path;
pub use transfer::sanitize_filename;
pub use transfer::{ImportReport, PurerefImportReport};

/// Covering-index aggregate for total direct item links per folder (active + trashed).
const BOOTSTRAP_FOLDER_COUNTS_SQL: &str = "SELECT folder_id, COUNT(*)
     FROM item_folders
     GROUP BY folder_id";

/// Covering-index aggregate for trashed direct item links per folder.
///
/// `CROSS JOIN` locks the outer loop to `items` via the compact partial covering index
/// `idx_items_trashed` (probing `item_folders` by PK), preventing SQLite without `sqlite_stat1`
/// from inverting the join into a full `item_folders` scan + 1.5M `items` primary-key lookups.
const BOOTSTRAP_TRASHED_FOLDER_COUNTS_SQL: &str = "SELECT ifo.folder_id, COUNT(*)
     FROM items i
     CROSS JOIN item_folders ifo ON ifo.item_id = i.id
     WHERE i.trashed_at_ms IS NOT NULL
     GROUP BY ifo.folder_id";

/// How a [`LiveLibrary::prewarm_queries`] run ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Prewarm {
    /// Every query was warmed.
    Done,
    /// The catalog was fresh but not every query was warmed: one needs SQLite (manual folder
    /// order) or its rows could not be read. Nothing may be recorded as warm for those.
    Skipped,
    /// The catalog was not fresh: nothing may be recorded as warm.
    Stale,
    /// The caller's cancel check fired (a library switch).
    Cancelled,
}

/// Debounces the catalog rebuild across a burst of commits from other processes (the daemon
/// applying a phone batch edit commits every few hundred milliseconds for minutes). Each commit
/// moves `data_version`, and a rebuild started during the burst is stale when it lands: without
/// this the catalog would be dropped and rebuilt over and over, the grid on SQLite throughout.
///
/// While the burst lasts the stale catalog is *held*: nothing reads it (the caller answers
/// from SQLite), so it never claims to be current. When `data_version` has stayed put for
/// [`Self::QUIET`] it is dropped and rebuilt once. A trickle that never goes quiet is given up
/// on after [`Self::MAX_HOLD`], so the catalog is rebuilt at most that often.
///
/// Release is driven by queries, and by a one-shot re-check armed by the first held query of an
/// episode (see [`LiveLibrary::recheck_catalog`]). The smart-folder count poll counts as a
/// query once a stale rebuild has landed (its key follows the catalog stamp), so that case
/// settles without a click. A foreign commit on a *fresh* catalog wakes nothing on an idle
/// desktop: it is noticed by the next query, as before the hold existed.
/// The desktop's own edits during a hold (ratings, tags) do restart the quiet clock: releasing
/// while they continue would start 1.5M-item rebuilds that each land stale.
/// The desktop's own bookkeeping commits (the palette backfill) are not foreign: they are
/// reported through [`Self::own_move`] and never restart the quiet clock.
#[derive(Default)]
pub(crate) struct ForeignCommits {
    state: Mutex<ForeignState>,
    /// `true` from the first held query of an episode until it ends (a quiet moment, the hold
    /// limit, or a fresh catalog): the cheap flag the hot path and `is_catalog_ready` read.
    holding: AtomicBool,
    /// Rebuilds requested by a release (a query's or the one-shot re-check's), counted in tests
    /// (tests never spawn the build). The desktop's own writes (Assistant change sets included)
    /// never request one: they patch the catalog in place, or, when a foreign commit landed
    /// beside theirs, leave it to the foreign-commit hold like any other foreign write.
    #[cfg(test)]
    pub(crate) rebuilds: AtomicU64,
}

#[derive(Default)]
struct ForeignState {
    /// The last `data_version` seen on a stale catalog.
    seen: Option<i64>,
    /// When it last moved.
    moved_at: Option<std::time::Instant>,
    /// Since when the catalog has been held without a quiet moment.
    held_since: Option<std::time::Instant>,
    /// A one-shot re-check is scheduled for this episode.
    armed: bool,
}

/// What a query that found the catalog stale should do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Hold {
    /// Keep the stale catalog (answer from SQLite). `arm`: this is the first held query of the
    /// episode, so schedule the one-shot re-check.
    Keep { arm: bool },
    /// Quiet, or held too long: drop it and rebuild.
    Release,
}

impl ForeignCommits {
    pub(crate) const QUIET: std::time::Duration = if cfg!(test) {
        std::time::Duration::from_millis(400)
    } else {
        std::time::Duration::from_secs(2)
    };
    pub(crate) const MAX_HOLD: std::time::Duration = std::time::Duration::from_secs(120);

    /// Called with the `data_version` a query just read while the catalog was stale.
    pub(crate) fn hold(&self, data_version: i64) -> Hold {
        self.hold_at(data_version, std::time::Instant::now())
    }

    pub(crate) fn hold_at(&self, data_version: i64, now: std::time::Instant) -> Hold {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.seen != Some(data_version) {
            state.seen = Some(data_version);
            state.moved_at = Some(now);
            state.held_since.get_or_insert(now);
        }
        let quiet = state
            .moved_at
            .is_some_and(|t| now.saturating_duration_since(t) >= Self::QUIET);
        let overdue = state
            .held_since
            .is_some_and(|t| now.saturating_duration_since(t) >= Self::MAX_HOLD);
        if quiet || overdue {
            *state = ForeignState::default();
            self.holding.store(false, Ordering::Release);
            Hold::Release
        } else {
            let arm = !state.armed;
            state.armed = true;
            self.holding.store(true, Ordering::Release);
            Hold::Keep { arm }
        }
    }

    /// Back-compat for callers that only want the yes/no.
    #[cfg(test)]
    pub(crate) fn holds_at(&self, data_version: i64, now: std::time::Instant) -> bool {
        matches!(self.hold_at(data_version, now), Hold::Keep { .. })
    }

    /// The one-shot re-check ran (or was abandoned): the next held query may arm another.
    pub(crate) fn disarm(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).armed = false;
    }

    /// A catalog that matches `data_version` was seen: any episode is over, so the next burst
    /// starts with a clean clock. A reader that read an older `data_version` than the episode
    /// has already seen does not end it (another query just began holding a newer one).
    pub(crate) fn fresh(&self, data_version: i64) {
        if self.holding.load(Ordering::Acquire) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.seen.is_some_and(|seen| seen > data_version) {
                return;
            }
            *state = ForeignState::default();
            self.holding.store(false, Ordering::Release);
        }
    }

    /// `true` while a stale catalog is being held.
    pub(crate) fn is_holding(&self) -> bool {
        self.holding.load(Ordering::Acquire)
    }

    /// The desktop's own commit moved `data_version` from `pre` to `post` (proven to be ours
    /// alone): not a foreign move. Only when `pre` is what the held catalog last saw; anything
    /// else stays conservative and counts as movement.
    pub(crate) fn own_move(&self, pre: i64, post: i64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.seen == Some(pre) {
            state.seen = Some(post);
        }
    }
}

/// A test hook run after each committed text chunk.
#[cfg(test)]
type TextChunkHook = Box<dyn FnMut(usize) + Send>;

/// Result of setting, resetting, or restoring a custom thumbnail / video cover on an item.
#[derive(Debug, Clone)]
pub struct CustomThumbUpdate {
    pub item_id: ItemId,
    pub old_path: Option<PathBuf>,
    pub new_path: Option<PathBuf>,
    pub palettes: Vec<ColorSwatch>,
    pub undo_before: Option<crate::undo::ThumbnailSnapshot>,
    pub undo_after: Option<crate::undo::ThumbnailSnapshot>,
}

/// Thumbnail-relevant item fields fetched from SQLite before setting or resetting a thumbnail.
struct ThumbItemState {
    eagle_id: String,
    name: String,
    ext: String,
    kind: MediaKind,
    phash: Option<u64>,
    palettes: Vec<ColorSwatch>,
}

/// Pre-fetched input for resolving an item's thumbnail path without touching SQLite.
pub(crate) enum ThumbHint {
    Cached(PathBuf),
    Disk {
        eagle_id: String,
        name: String,
        ext: String,
    },
}

/// Coalescing window for `PRAGMA data_version` probes on the hot `resolve_thumb_for_item` path,
/// avoiding per-lookup `dv_conn` mutex contention during grid/tile rendering.
const FOREIGN_THUMB_PROBE_INTERVAL_MS: u64 = 250;
/// Maximum number of externally modified items surgically evicted from `resolved_thumbs` before
/// falling back to a bounded clear (e.g. after a bulk external import/migration).
const SURGICAL_THUMB_INVALIDATION_LIMIT: usize = 1024;

/// Tracks SQLite `data_version`, writer connection `data_version`, local commit count,
/// `items.modified_at_ms` watermark (including equal-ms tie IDs), and table cardinality so
/// external commits surgically evict affected `resolved_thumbs` entries while pure local
/// desktop writes preserve all 65,536 cached paths.
struct ForeignThumbSyncState {
    data_version: i64,
    writer_dv: i64,
    writer_commits: u64,
    cardinality_commits: u64,
    last_checked_modified_at_ms: i64,
    watermark_ids: Option<HashSet<ItemId>>,
    item_count: i64,
    max_item_id: i64,
}

/// RAII guard held around a bookkeeping commit (from right before `tx.commit()` until after
/// `restamp_after_bookkeeping`) so concurrent `with_fresh_catalog_dv` callers never mistake our
/// own bookkeeping `data_version` bump for a foreign commit.
pub(crate) struct BookkeepingCommitGuard<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for BookkeepingCommitGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Thread-safe handle to an opened local Phoenix SQLite database + read-only Eagle media root.
pub struct LiveLibrary {
    /// The single writer connection (edits only).
    db: Mutex<PhoenixDb>,
    /// Commits made through `db`, bumped by SQLite's commit hook on that connection, so every
    /// write path counts (a `data_version` read never sees them: SQLite reports a connection
    /// only the commits of *other* connections). A catalog patch is sealed only when this moved
    /// by exactly the commits the patching write made itself (see [`WriteStamp`]).
    writer_commits: Arc<AtomicU64>,
    /// Local commits on `db` that inserted or deleted at least one row in `items` (tracked via
    /// SQLite's `update_hook` + `commit_hook`/`rollback_hook`), so local UPDATE/bookkeeping
    /// commits never run a 1.5M-row `SELECT COUNT(*) FROM items` scan.
    local_cardinality_commits: Arc<AtomicU64>,
    /// Commits through the writer connection that change nothing the catalog indexes (the
    /// palette-key, EXIF, and pHash backfills, plus undo journal). They are subtracted from
    /// [`Self::writer_commits`] when a write proves its commit was the only one, so a backfill
    /// step landing between another write's commit and its catalog seal costs no rebuild.
    bookkeeping_commits: AtomicU64,
    /// Number of bookkeeping commits currently in the narrow window between `tx.commit()` and
    /// `restamp_after_bookkeeping`. While `> 0`, `with_fresh_catalog_dv` will never mistake the
    /// in-flight bookkeeping `data_version` bump for a foreign commit or drop `FastCatalog`.
    bookkeeping_in_flight: AtomicUsize,
    /// How long [`Self::lock_writer_ready`] is patient, in milliseconds (a field so a test can
    /// make a busy database fail fast).
    writer_patience_ms: AtomicU64,
    /// Rows per transaction of a text batch (names, notes, URLs); tests shrink it.
    text_chunk_rows: std::sync::atomic::AtomicUsize,
    /// Test hook run after each committed text chunk, with no lock held.
    #[cfg(test)]
    text_chunk_hook: Mutex<Option<TextChunkHook>>,
    /// Read-only connection of the interruptible stage queries (first page, snapshot).
    query_conn: Mutex<rusqlite::Connection>,
    /// Opened alongside the writer so an export cannot resolve the selected item IDs
    /// against a different catalog that later appears at the same path.
    export_reader: Mutex<PhoenixDb>,
    /// Pool of 4 dedicated read-only connections for concurrent scroll chunk hydration
    /// (`hydrate_ids`), so all 4 `ItemStore` workers run in parallel without lock contention.
    hydrate_conns: [Mutex<rusqlite::Connection>; 4],
    hydrate_rr: std::sync::atomic::AtomicUsize,
    /// Path to persistent local SSD resolved-thumbnail path index (`<data_dir>/thumb_paths.idx`).
    thumb_index_path: Option<PathBuf>,
    /// Path to persistent local SSD resolved-folder-cover index (`<data_dir>/folder_covers.idx`).
    folder_cover_index_path: Option<PathBuf>,
    /// Dedicated uncontended read-only connection used ONLY for `PRAGMA data_version` (~5 µs)
    /// so `FastCatalog` freshness checks NEVER wait behind `aux_conn` or thumbnail-sync queries.
    dv_conn: Mutex<rusqlite::Connection>,
    /// Dedicated read-only connection used ONLY for foreign-commit thumbnail reconciliation and
    /// watermark lookups, keeping `dv_conn` strictly leaf-only for `PRAGMA data_version`.
    thumb_sync_conn: Mutex<rusqlite::Connection>,
    /// Read-only connection of the small lookups (bootstrap, detail, covers, tags, hints).
    aux_conn: Mutex<rusqlite::Connection>,
    pub db_path: PathBuf,
    /// `db_path` canonicalized once at open (off the UI thread), so "is this the open
    /// library?" never touches the disk while the UI draws.
    pub canonical_db_path: Option<PathBuf>,
    pub library_root: Option<PathBuf>,
    pub library_name: String,
    /// Where this library's files live ([`phoenix_db::layout`]): `<library>/suzaku/` for a
    /// migrated library, otherwise the directory of the database.
    pub layout: phoenix_db::layout::Layout,
    /// Disconnecting this channel stops the fallback worker on a library switch.
    #[cfg(not(test))]
    _snapshot_worker: Option<std::sync::mpsc::Sender<()>>,
    /// Disconnecting this channel stops the standalone scheduled-backup fallback worker.
    #[cfg(not(test))]
    _backup_worker: Option<std::sync::mpsc::Sender<()>>,
    /// The kind of disk the Eagle library is on (read once at open; `None` without a library and
    /// under test).
    pub drive: Option<phoenix_db::layout::DriveInfo>,
    /// `true` once `<data_dir>/uploads/` exists, so lookups of Eagle items skip that extra probe.
    uploads_present: std::sync::atomic::AtomicBool,
    /// Cached `ItemId -> (eagle_id, name, ext)` for the resident rows & inspector so disk path
    /// resolution never needs a round-trip per thumbnail frame.
    path_hints: Mutex<HashMap<ItemId, (String, String, String)>>,
    /// Cached `ItemId -> resolved thumbnail PathBuf` (up to 65,536 entries) so jumping back to
    /// previously visited regions never re-runs disk `stat`/`read_dir` storms on USB drives.
    resolved_thumbs: Mutex<HashMap<ItemId, PathBuf>>,
    /// Cached `ItemId -> modified_at_ms` recorded alongside `resolved_thumbs`, so items updated
    /// externally (e.g. via `POST /api/item/setThumbnail`) invalidate both path & tile caches.
    thumb_modified_stamps: Mutex<HashMap<ItemId, i64>>,
    /// Tracks SQLite `data_version`, local commit count, and `items.modified_at_ms` watermark so
    /// foreign DB writes (e.g. `phoenixd`) surgically evict only modified items from
    /// `resolved_thumbs` without wiping all 65,536 cached paths.
    foreign_thumb_sync: Mutex<ForeignThumbSyncState>,
    /// Monotonic base instant used for lock-free coalesced `PRAGMA data_version` checks on the
    /// hot `resolve_thumb_for_item` lookup path.
    opened_at: std::time::Instant,
    /// Milliseconds since `opened_at` (+ 1; `0` = never probed yet) of the last coalesced
    /// foreign-commit probe on `resolve_thumb_for_item`.
    last_thumb_dv_probe_ms: AtomicU64,
    /// Coalesces background foreign-commit thumbnail syncs so `with_fresh_catalog_dv` never
    /// blocks the UI thread on SQLite queries.
    foreign_thumb_sync_running: AtomicBool,
    foreign_thumb_sync_target_dv: AtomicI64,
    #[cfg(test)]
    thumb_dv_probe_count: AtomicU64,
    #[cfg(test)]
    foreign_commit_triggers: AtomicU64,
    #[cfg(test)]
    board_disk_probe_count: AtomicU64,
    /// `true` while Desktop Read-Only Mode is active: background EXIF backfill and lazy query
    /// EXIF persistence skip all SQLite writes while active.
    read_only_mode: AtomicBool,
    /// `true` while a background camera-EXIF SQLite backfill runs (at most one per library).
    exif_backfill_running: AtomicBool,
    /// Another pass was asked for while one was running.
    exif_backfill_again: AtomicBool,
    /// Password-protected folders open this session, whose items may be indexed.
    pub(crate) exif_unlocked_folders: Mutex<HashSet<FolderId>>,
    /// Pending callbacks registered via `spawn_exif_backfill_notifying` while a backfill pass is
    /// already in flight; drained and invoked once that pass finishes with new EXIF rows.
    #[allow(clippy::type_complexity)]
    exif_backfill_waiters: Mutex<Vec<Box<dyn FnOnce() + Send + 'static>>>,
    /// Items whose original image was unreadable/missing when probing EXIF this session.
    /// They are tried again after a while, since a drive or share may only be briefly away.
    exif_failed: Mutex<HashMap<i64, std::time::Instant>>,
    /// EXIF rows read in Read-Only Mode, which cannot store them in `item_exif`.
    exif_read_only_rows: Mutex<HashMap<u32, phoenix_db::exif::ItemExifRow>>,
    /// Priority-scheduled OCR backfill queue, engine, and cached progress counts.
    ocr_state: Mutex<ocr_backfill::OcrBackfillState>,
    /// Priority-scheduled SigLIP2 embedding index, backfill queue, and sidecar persistence state.
    pub(crate) siglip2_state: Mutex<crate::siglip2::backfill::Siglip2BackfillState>,
    /// Cached `FolderId -> (ItemId, resolved cover PathBuf)` persisted in
    /// `<data_dir>/folder_covers.idx`. Storing `ItemId` lets us validate against `FastCatalog`
    /// and invalidate cleanly when items are trashed, moved, deleted, or missing on disk.
    resolved_folder_covers: Mutex<HashMap<FolderId, (ItemId, PathBuf)>>,
    /// Cached `FolderId -> (name, parent_id, item_count)` lookup for fast inspector metadata.
    folder_names: Mutex<FolderNameCache>,
    /// High-speed in-memory columnar + RoaringBitmap catalog loaded asynchronously right after
    /// open, tagged with `dv_conn`'s SQLite `PRAGMA data_version` (stored atomically so
    /// bookkeeping restamps only need a shared read lock and never block behind catalog queries).
    catalog: Arc<RwLock<Option<(AtomicI64, FastCatalog)>>>,
    /// Prevents overlapping background catalog rebuilds.
    catalog_building: Arc<AtomicBool>,
    /// `true` while a perceptual-hash backfill runs (at most one per library).
    phash_backfill_running: AtomicBool,
    /// Cached MIH index keyed by `(data_version, bookkeeping_commits, excluded_folders)` so
    /// sensitivity toggles reuse the built index without leaking locked folders across lock state.
    #[allow(clippy::type_complexity)]
    phash_mih_cache: Mutex<
        Option<(
            (i64, u64, Vec<FolderId>),
            Arc<phoenix_media::hash::MihIndex>,
        )>,
    >,
    /// Items the pHash backfill could not hash this session (no readable thumbnail): skipped by
    /// later runs and left out of [`Self::count_unhashed_images`], so the Similar summary can
    /// settle and no scan decodes them again until the next launch.
    phash_failed: Mutex<HashSet<i64>>,
    /// Notified whenever a background [`FastCatalog`] build finishes (or an in-flight query is
    /// interrupted), so async snapshot queries waiting on startup warmup wake immediately without
    /// launching a competing 1.5M-row SQLite scan.
    catalog_build_signal: Arc<(Mutex<()>, Condvar)>,
    #[cfg(test)]
    sql_snapshot_scans: std::sync::atomic::AtomicUsize,
    /// Set while a smart-view re-warm job is queued (coalesces bursts of mutations).
    #[cfg_attr(test, allow(dead_code))]
    smart_view_rewarm_pending: Arc<AtomicBool>,
    /// Cancels the statement a first-page, snapshot or chunk query is running on `query_conn`;
    /// see [`Self::interrupt_running_query`]. It belongs to the read connection, so it can never
    /// cancel a write or a detail read.
    interrupt: rusqlite::InterruptHandle,
    /// `true` while a stage query is executing on `query_conn`. The mutex doubles as the gate
    /// that keeps an interrupt from landing on the next query that starts right after.
    query_running: Mutex<bool>,
    /// Serialises Eagle sync passes (startup sync vs. the live watcher). Shared by every
    /// `LiveLibrary` open on the same database file (see `eagle_sync::gate_for`).
    eagle_sync_gate: Arc<Mutex<()>>,
    /// What a full Eagle sync pass keeps for the next one (id sets, file signatures).
    eagle_sync_cache: Mutex<eagle_sync::SyncCache>,
    /// Set when rows were deleted outside the sync (Empty Trash): the next pass drops its id
    /// sets, which still list them, so an item that reappears in Eagle is imported again.
    eagle_cache_stale: AtomicBool,
    /// Coalesces catalog rebuilds across a burst of Eagle sync writes.
    eagle_refresh: eagle_sync::CatalogRefresh,
    /// Coalesces catalog rebuilds across a burst of commits from other processes.
    foreign_commits: ForeignCommits,
    /// What the one-shot re-check of a held catalog needs: this library's shared handle and the
    /// UI waker.
    recheck: Mutex<Option<RecheckHandle>>,
}

/// The shared handle and UI waker of the one-shot catalog re-check.
type RecheckHandle = (
    std::sync::Weak<LiveLibrary>,
    Option<Arc<dyn Fn() + Send + Sync>>,
);

/// Cancellation token for a library query (first page or snapshot): the query is abandoned once `current` no longer equals
/// `mine` (the app bumps the shared generation whenever a newer query supersedes this one).
#[derive(Clone)]
pub struct QueryCancel {
    pub current: Arc<AtomicU64>,
    pub mine: u64,
}

impl QueryCancel {
    pub fn cancelled(&self) -> bool {
        self.current.load(Ordering::SeqCst) != self.mine
    }
}

/// A locked read-only connection; `conn()` mirrors [`PhoenixDb::conn`] so read paths read alike.
pub(crate) struct ReadGuard<'a>(std::sync::MutexGuard<'a, rusqlite::Connection>);

impl ReadGuard<'_> {
    pub(crate) fn conn(&self) -> &rusqlite::Connection {
        &self.0
    }
}

/// Matches above which an uncached query leaves the UI thread. Up to here an uncached build
/// costs ~10–30 ms in release (worst case: a sparse filter or a Name sort, see
/// `smart_view_timing_on_1_5m_items` in `fast_catalog.rs`), one or two frames instead of an
/// async round trip with a stale grid. Cached queries (every smart view) are O(1) at any size.
const MAX_SYNC_ITEMS: usize = 250_000;

/// Sorts the id lookups of freshly warmed snapshots in parallel. Call with no catalog lock held.
fn build_lookups(snapshots: &[Arc<QuerySnapshot>]) {
    use rayon::prelude::*;
    snapshots.par_iter().for_each(|snap| snap.ensure_lookup());
}

/// Opens a read-only WAL connection to `path` that waits (not fails) behind a checkpoint or a
/// writer. Runs no migration and no `journal_mode` pragma: the writer connection did both.
/// A fresh read-only connection of `lib`'s database (tests compare a rebuilt catalog).
#[cfg(test)]
pub(crate) fn open_read_only_for_test(lib: &LiveLibrary) -> rusqlite::Connection {
    open_read_only(&lib.db_path).expect("read-only conn")
}

pub(crate) fn open_read_only(path: &Path) -> phoenix_core::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| storage_error(format!("open read-only sqlite db: {e}")))?;
    conn.busy_timeout(std::time::Duration::from_millis(5_000))
        .map_err(|e| storage_error(format!("set read busy_timeout: {e}")))?;
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;",
    )
    .map_err(|e| storage_error(format!("configure read connection: {e}")))?;
    register_palette_functions(&conn)?;
    Ok(conn)
}

/// SQL twins of the fast catalog's palette indexing (see `FastCatalog::build_from_conn`), so a
/// colour filter means the same thing on the SQL path as on the catalog path:
/// `srgb_bin(r, g, b)` is the exact OKLab bin of a swatch, `rgb_bucket(r, g, b)` its hue bucket.
fn register_palette_functions(conn: &rusqlite::Connection) -> phoenix_core::Result<()> {
    use rusqlite::functions::FunctionFlags;
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    let channel = |ctx: &rusqlite::functions::Context<'_>, i: usize| {
        ctx.get::<i64>(i).unwrap_or(0).clamp(0, 255) as u8
    };
    conn.create_scalar_function("srgb_bin", 3, flags, move |ctx| {
        Ok(i64::from(phoenix_media::palette::srgb_to_oklab_bin(
            channel(ctx, 0),
            channel(ctx, 1),
            channel(ctx, 2),
        )))
    })
    .map_err(|e| storage_error(format!("register srgb_bin: {e}")))?;
    conn.create_scalar_function("rgb_bucket", 3, flags, move |ctx| {
        let bucket = crate::fast_catalog::classify_rgb_color(
            channel(ctx, 0),
            channel(ctx, 1),
            channel(ctx, 2),
        );
        Ok(crate::fast_catalog::color_bucket_index(bucket) as i64)
    })
    .map_err(|e| storage_error(format!("register rgb_bucket: {e}")))?;
    conn.create_scalar_function("bin_bucket", 1, flags, move |ctx| {
        Ok(bucket_of_stored_bin(channel(ctx, 0)))
    })
    .map_err(|e| storage_error(format!("register bin_bucket: {e}")))?;
    Ok(())
}

/// The colour bucket index a stored OKLab bin belongs to (`-1` for none): what a placeholder
/// swatch (black RGB, real stored bin) is classified by, mirroring the catalog's
/// `bins_for_color(bucket).contains(bin)` rule.
fn bucket_of_stored_bin(bin: u8) -> i64 {
    static TABLE: std::sync::OnceLock<[i8; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [-1i8; 256];
        for bucket in crate::state::ColorFilterBucket::ALL {
            let index = crate::fast_catalog::color_bucket_index(bucket) as i8;
            for b in bins_for_color(bucket) {
                table[usize::from(b)] = index;
            }
        }
        table
    });
    i64::from(table[usize::from(bin)])
}

/// The `item_palettes` rows (alias `cp`) that count towards an item's colours, exactly as the
/// catalog indexes them: the dominant swatch (`rank = 0`) or any swatch covering at least 10%.
/// Eagle-adopted libraries store percentages (`60.0`), natively written rows fractions (`0.6`),
/// so a ratio above `1` is divided by 100 first.
const SIGNIFICANT_SWATCH_SQL: &str = "(cp.rank = 0 OR \
     (CASE WHEN cp.ratio > 1.0 THEN cp.ratio / 100.0 ELSE cp.ratio END) >= 0.10)";

/// A swatch written by the old Eagle parser: black RGB with a real stored bin. Its RGB is not
/// trustworthy, only its stored bin is.
const PLACEHOLDER_SWATCH_SQL: &str =
    "(cp.r = 0 AND cp.g = 0 AND cp.b = 0 AND COALESCE(cp.oklab_bin, 0) <> 0)";

/// `i.id IN (…)` over the items with a significant swatch in one of `placeholders`' bins: the
/// stored bin, or (unless the swatch is a placeholder) the bin computed from its RGB.
///
/// Every branch is an indexed lookup (`idx_item_palettes_bin_ratio`, `idx_item_palettes_exact_bin`).
/// A row whose `exact_bin` the background backfill has not filled yet (NULL) is still answered
/// correctly, by computing the bin from its RGB: that last branch reads only the NULL rows.
fn swatch_in_bins_sql(placeholders: &str) -> String {
    format!(
        "i.id IN (SELECT cp.item_id FROM item_palettes cp WHERE {SIGNIFICANT_SWATCH_SQL} \
         AND (cp.oklab_bin IN ({placeholders}) \
              OR cp.exact_bin IN ({placeholders}) \
              OR (cp.exact_bin IS NULL AND NOT {PLACEHOLDER_SWATCH_SQL} \
                  AND srgb_bin(cp.r, cp.g, cp.b) IN ({placeholders}))))"
    )
}

/// `i.id IN (…)` over the items with a significant swatch in hue bucket `?{idx}`. `in_bins` is
/// the stored-bin test used for a placeholder swatch that has no `hue_bucket` yet. Same shape as
/// [`swatch_in_bins_sql`]: an indexed lookup, plus a read of the not-yet-filled NULL rows.
fn swatch_in_bucket_sql(in_bins: &str, idx: usize) -> String {
    format!(
        "i.id IN (SELECT cp.item_id FROM item_palettes cp WHERE {SIGNIFICANT_SWATCH_SQL} \
         AND (cp.hue_bucket = ?{idx} \
              OR (cp.hue_bucket IS NULL AND CASE WHEN {PLACEHOLDER_SWATCH_SQL} THEN {in_bins} \
                       ELSE rgb_bucket(cp.r, cp.g, cp.b) = ?{idx} END)))"
    )
}

/// Clears [`LiveLibrary::query_running`] when a query ends, on every exit path.
struct RunningQuery<'a>(&'a Mutex<bool>);

impl Drop for RunningQuery<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
}

/// The `(exact_bin, hue_bucket)` a swatch is indexed by: what the SQL colour filters compute for
/// a row whose keys are still NULL (`srgb_bin`, `rgb_bucket`, and for a placeholder swatch the
/// stored bin and `bin_bucket`).
fn palette_keys_of(r: i64, g: i64, b: i64, oklab_bin: i64) -> (i64, i64) {
    let channel = |v: i64| v.clamp(0, 255) as u8;
    if r == 0 && g == 0 && b == 0 && oklab_bin != 0 {
        (oklab_bin, bucket_of_stored_bin(channel(oklab_bin)))
    } else {
        let bin = phoenix_media::palette::srgb_to_oklab_bin(channel(r), channel(g), channel(b));
        let bucket = crate::fast_catalog::classify_rgb_color(channel(r), channel(g), channel(b));
        (
            i64::from(bin),
            crate::fast_catalog::color_bucket_index(bucket) as i64,
        )
    }
}

/// The row count of the next backfill transaction: halves after a lock hold well past the
/// budget (a commit's cost grows with the pages it dirties), doubles after a short one.
fn next_backfill_rows(rows: usize, held: std::time::Duration) -> usize {
    if held > PALETTE_BACKFILL_BUDGET * 2 {
        (rows / 2).max(PALETTE_BACKFILL_MIN_ROWS)
    } else if held < PALETTE_BACKFILL_BUDGET / 2 {
        (rows * 2).min(PALETTE_BACKFILL_ROWS)
    } else {
        rows
    }
}

/// The write probe never sleeps under the shared connection mutex. All backoff happens
/// between probes, after releasing the mutex, until the writer runs out of patience.
const WRITER_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);
const WRITER_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);

/// What [`LiveLibrary::begin_write`] read once SQLite's write lock was held: the proof a catalog
/// patch needs that the commit it mirrors was the only one (see
/// [`LiveLibrary::own_commit_post_dv`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteStamp {
    /// The catalog connection's `data_version` before our commit.
    pub(crate) pre_dv: i64,
    /// The writer connection's own `data_version` before our commit; it moves only for other
    /// connections' commits.
    writer_dv: i64,
    /// [`LiveLibrary::writer_commits`] when the write lock was taken: another thread's commit
    /// through the same writer connection moves the counter and `writer_dv` stays put.
    commits_at_start: u64,
    /// How many commits the write itself makes (one, or one per chunk of a chunked write).
    own_commits: u64,
}

impl WriteStamp {
    /// This stamp for a write that committed `commits` transactions (a chunked batch).
    pub(crate) fn spanning(mut self, commits: u64) -> Self {
        self.own_commits = commits;
        self
    }
}

/// Rows per palette-key backfill transaction, and how long one may hold the writer lock.
const PALETTE_BACKFILL_ROWS: usize = 500;
/// A passive WAL checkpoint runs after this many backfill transactions.
const PALETTE_BACKFILL_CHECKPOINT_EVERY: usize = 4;
/// The fewest rows a transaction shrinks to when commits turn out slow.
const PALETTE_BACKFILL_MIN_ROWS: usize = 32;
const PALETTE_BACKFILL_BUDGET: std::time::Duration = std::time::Duration::from_millis(10);
/// The shortest pause between two backfill transactions.
const PALETTE_BACKFILL_PAUSE: std::time::Duration = std::time::Duration::from_millis(15);
/// How often a waiting backfill looks at whether the catalog build is done.
const PALETTE_BACKFILL_BUILD_POLL: std::time::Duration = std::time::Duration::from_millis(50);
/// A transient failure is retried after `BASE * 2^n` (at most `MAX`), this many times in a row.
const PALETTE_BACKFILL_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(25);
const PALETTE_BACKFILL_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(5);
const PALETTE_BACKFILL_MAX_RETRIES: u32 = 60;

/// The pragmas of a backfill transaction: no autocheckpoint inside the commit, and (WAL only)
/// no fsync per commit.
fn backfill_pragmas(wal: bool) -> &'static str {
    if wal {
        "PRAGMA wal_autocheckpoint = 0; PRAGMA synchronous = NORMAL"
    } else {
        "PRAGMA wal_autocheckpoint = 0"
    }
}

/// Whether `error` says another connection holds the lock (`SQLITE_BUSY` / `SQLITE_LOCKED`): a
/// condition that passes, unlike a corrupt or read-only database.
fn is_transient_sqlite_error(error: &phoenix_core::PhoenixError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("database is locked")
        || text.contains("database table is locked")
        || text.contains(&WRITER_BUSY_MESSAGE.to_ascii_lowercase())
}

/// The error [`LiveLibrary::lock_writer_ready`] gives once its patience runs out (another
/// process holds SQLite's write lock); transient like `database is locked`.
const WRITER_BUSY_MESSAGE: &str = "the library is busy (another Suzaku process is writing)";

/// Runs the test hook that lands a foreign commit right after ours (a no-op outside tests).
fn run_commit_hook() {
    #[cfg(test)]
    BEFORE_OWN_COMMIT_CHECK.with(|hook| {
        if let Some(f) = hook.borrow_mut().as_mut() {
            f();
        }
    });
}

/// The outcome of one palette-key backfill transaction.
pub(crate) struct BackfillStep {
    pub(crate) filled: usize,
    /// How long the writer mutex was held (and SQLite's write lock with it).
    pub(crate) held: std::time::Duration,
    /// The part of `held` the commit took.
    #[cfg(test)]
    pub(crate) commit: std::time::Duration,
}

// Test hook: runs after a write committed and before its catalog version is read (another
// process "commits" here).
#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_OWN_COMMIT_CHECK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

type FolderNameCache = HashMap<FolderId, (String, Option<FolderId>, u32)>;
/// `(eagle_id, name, ext)` of an item, enough to locate its files in an Eagle `.info` directory.
type ItemFileHint = (String, String, String);

impl std::fmt::Debug for LiveLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveLibrary")
            .field("db_path", &self.db_path)
            .field("library_root", &self.library_root)
            .field("library_name", &self.library_name)
            .finish()
    }
}

/// Snapshot of top-level library metadata loaded once when opening a live database.
pub struct LoadedLibraryBootstrap {
    pub folders: Vec<Folder>,
    pub folder_meta: HashMap<FolderId, FolderDisplayMeta>,
    pub tag_catalog: HashMap<TagId, TagDisplayInfo>,
    pub tag_groups: Vec<TagGroup>,
    pub tag_group_members: HashMap<TagGroupId, Vec<TagId>>,
    pub tag_parents: HashMap<TagId, TagId>,
    pub total_items: u32,
    pub recent_count: u32,
    pub unsorted_count: u32,
    pub untagged_count: u32,
    pub favourites_count: u32,
    pub trash_count: u32,
    pub initial_folder: Option<FolderId>,
    /// The library's saved Undo / Redo history (`desktop_undo_journal`).
    pub undo_journal: crate::undo_journal::LoadedJournal,
    /// Moodboards parsed off the UI thread from `<data_dir>/boards.json` during bootstrap.
    pub boards: Result<Vec<phoenix_core::board::Moodboard>, String>,
}

/// Reads every tag group in id order.
pub(crate) fn read_tag_groups(conn: &rusqlite::Connection) -> Vec<TagGroup> {
    let mut groups = Vec::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT id, name, color_hex, collapsed_by_default FROM tag_groups ORDER BY id ASC")
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok(TagGroup {
                id: TagGroupId(row.get::<_, u32>(0)?),
                name: row.get(1)?,
                color_hex: row.get(2)?,
                collapsed_by_default: row.get::<_, i64>(3)? != 0,
            })
        })
    {
        groups.extend(rows.flatten());
    }
    groups
}

/// Tag catalog, tag groups, exact group-to-tag membership map, and `tag -> parent` hierarchy map.
pub type TagCatalogBundle = (
    HashMap<TagId, TagDisplayInfo>,
    Vec<TagGroup>,
    HashMap<TagGroupId, Vec<TagId>>,
    HashMap<TagId, TagId>,
);

/// Tag groups + tag catalog: id → (name, group name; `General` when ungrouped),
/// plus the exact `TagGroupId -> Vec<TagId>` membership map and `TagId -> TagId` parent links.
fn read_tag_catalog_and_groups(conn: &rusqlite::Connection) -> TagCatalogBundle {
    let tag_groups = read_tag_groups(conn);
    let group_names: HashMap<u32, String> = tag_groups
        .iter()
        .map(|g| (g.id.0, g.name.clone()))
        .collect();
    let mut tag_catalog = HashMap::new();
    let mut tag_group_members: HashMap<TagGroupId, Vec<TagId>> = HashMap::new();
    let mut tag_parents: HashMap<TagId, TagId> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, name, group_id, parent_id FROM tags")
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<u32>>(2)?,
                row.get::<_, Option<u32>>(3)?,
            ))
        })
    {
        for (tid, name, gid, pid) in rows.flatten() {
            let tag_id = TagId(tid);
            if let Some(g) = gid {
                tag_group_members
                    .entry(TagGroupId(g))
                    .or_default()
                    .push(tag_id);
            }
            if let Some(p) = pid {
                tag_parents.insert(tag_id, TagId(p));
            }
            let group = gid
                .and_then(|g| group_names.get(&g).cloned())
                .unwrap_or_else(|| "General".to_string());
            tag_catalog.insert(tag_id, TagDisplayInfo { name, group });
        }
    }
    (tag_catalog, tag_groups, tag_group_members, tag_parents)
}

/// The folder tree and tag catalog, without item counters (see [`LiveLibrary::load_folder_tree`]).
pub struct FolderTree {
    pub folders: Vec<Folder>,
    pub folder_meta: HashMap<FolderId, FolderDisplayMeta>,
    pub tag_catalog: HashMap<TagId, TagDisplayInfo>,
    pub tag_groups: Vec<TagGroup>,
    pub tag_group_members: HashMap<TagGroupId, Vec<TagId>>,
    pub tag_parents: HashMap<TagId, TagId>,
}

/// Everything that defines which items the grid shows and in what order. Two equal queries
/// show the same list, so a refresh with an unchanged query keeps the scroll position and only
/// a changed query resets it to the top.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveQuery {
    pub folder: Option<FolderId>,
    pub search: String,
    pub filter: Filter,
    pub include_subfolders: bool,
    pub orientation: Option<OrientationFilter>,
    pub color: Option<ColorFilterBucket>,
    pub untagged_only: bool,
    pub unsorted_only: bool,
    pub trash_view: bool,
    pub sort_key: SortKey,
    pub sort_dir: SortDir,
    /// Predicates beyond [`Filter`]: date, size, resolution, search scope, image search, …
    pub extra: crate::filters::ExtraQuery,
}

/// The first-paint batch of a query: its first rows, hydrated.
pub struct LiveQueryPage {
    pub items: Vec<ItemSummary>,
    pub media_paths: HashMap<ItemId, (PathBuf, u8)>,
}

/// Rows plus the thumbnails resolved for them.
type HydratedRows = (Vec<ItemSummary>, HashMap<ItemId, (PathBuf, u8)>);

/// The SQL pieces of a [`LiveQuery`].
struct BuiltQuery {
    cte_sql: String,
    join_sql: String,
    where_sql: String,
    order_sql: String,
    binds: Vec<rusqlite::types::Value>,
}

/// Columns of one hydrated item row, read by [`read_item_row`].
const ITEM_COLUMNS: &str =
    "i.id, i.eagle_id, i.name, i.ext, i.kind, i.size_bytes, i.width, i.height,
                    i.duration_ms, i.created_at_ms, i.rating, i.content_rating, i.favourite, i.seen,
                    i.modified_at_ms";

fn storage_error(msg: String) -> phoenix_core::PhoenixError {
    phoenix_core::PhoenixError::Storage(msg)
}

/// Reads one [`ITEM_COLUMNS`] row into its summary, Eagle id, and `modified_at_ms`.
fn read_item_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(ItemSummary, String, i64)> {
    let id = ItemId(r.get::<_, u32>(0)?);
    let eagle_id: String = r.get(1)?;
    let name: String = r.get(2)?;
    let ext: String = r.get(3)?;
    let kind_str: String = r.get(4)?;
    let size_bytes: u64 = r.get::<_, i64>(5)?.max(0) as u64;
    let width: u32 = r.get::<_, i64>(6)?.max(0) as u32;
    let height: u32 = r.get::<_, i64>(7)?.max(0) as u32;
    let duration_ms: Option<u64> = r.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u64);
    let created_at_ms: i64 = r.get(9)?;
    let rating: u8 = r.get::<_, i64>(10)?.clamp(0, 5) as u8;
    let cr_str: String = r.get(11)?;
    let favourite: bool = r.get::<_, i64>(12)? != 0;
    let seen: bool = r.get::<_, i64>(13)? != 0;
    let modified_at_ms: i64 = r.get(14)?;
    Ok((
        ItemSummary {
            id,
            name,
            ext,
            kind: parse_media_kind(&kind_str),
            size_bytes,
            width,
            height,
            duration_ms,
            created_at_ms,
            rating,
            content_rating: ContentRating::from_str_or_unrated(&cr_str),
            favourite,
            seen,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        },
        eagle_id,
        modified_at_ms,
    ))
}

impl LiveLibrary {
    /// Returns the default per-user Suzaku SQLite database path: `Suzaku/suzaku.db` (a legacy
    /// `Phoenix/phoenix.db` keeps being used so libraries created before the rebrand open in
    /// place), or wherever the library was moved to (see [`phoenix_db::layout::default_db_path`]).
    pub fn default_db_path() -> Option<PathBuf> {
        phoenix_db::layout::default_db_path()
    }

    /// The per-user data directory (settings, plugins, daemon runtime files).
    pub fn user_dir() -> Option<PathBuf> {
        phoenix_db::layout::user_dir()
    }

    /// [`Self::open`] after bringing the library's files up to the current layout (migration into
    /// `<library>/suzaku/`, a pending database move; see
    /// [`phoenix_db::layout::prepare`]). `progress` gets short status lines. Tests skip the
    /// preparation: they build their own layouts.
    pub fn open_prepared(
        db_path: &Path,
        progress: &mut dyn FnMut(&str),
    ) -> phoenix_core::Result<Self> {
        #[cfg(not(test))]
        {
            let user = user_dir_for_layout();
            let (layout, _report) = phoenix_db::layout::prepare(db_path, user.as_deref(), progress)
                .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
            Self::open_at(layout)
        }
        #[cfg(test)]
        {
            let _ = progress;
            Self::open(db_path)
        }
    }

    /// Tests supply their own non-migrating layout.
    #[cfg(test)]
    pub fn open(db_path: &Path) -> phoenix_core::Result<Self> {
        Self::open_at(phoenix_db::layout::resolve(
            db_path,
            user_dir_for_layout().as_deref(),
        ))
    }

    fn open_at(layout: phoenix_db::layout::Layout) -> phoenix_core::Result<Self> {
        let db_path = layout.db_path.as_path();
        let mut db = PhoenixDb::open(db_path)?;
        register_palette_functions(db.conn())?;
        let writer_commits = Arc::new(AtomicU64::new(0));
        let local_cardinality_commits = Arc::new(AtomicU64::new(0));
        {
            let tx_cardinality_changed = Arc::new(AtomicBool::new(false));
            let upd_flag = Arc::clone(&tx_cardinality_changed);
            db.conn_mut()
                .update_hook(Some(
                    move |action: rusqlite::hooks::Action, _db: &str, table: &str, _rowid: i64| {
                        if table == "items"
                            && matches!(
                                action,
                                rusqlite::hooks::Action::SQLITE_INSERT
                                    | rusqlite::hooks::Action::SQLITE_DELETE
                            )
                        {
                            upd_flag.store(true, Ordering::Relaxed);
                        }
                    },
                ))
                .map_err(|e| storage_error(format!("register SQLite update hook: {e}")))?;
            let commit_flag = Arc::clone(&tx_cardinality_changed);
            let card_commits = Arc::clone(&local_cardinality_commits);
            let counter = Arc::clone(&writer_commits);
            db.conn_mut()
                .commit_hook(Some(move || {
                    if commit_flag.swap(false, Ordering::AcqRel) {
                        card_commits.fetch_add(1, Ordering::AcqRel);
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    false
                }))
                .map_err(|e| storage_error(format!("register SQLite commit hook: {e}")))?;
            let rb_flag = tx_cardinality_changed;
            db.conn_mut()
                .rollback_hook(Some(move || {
                    rb_flag.store(false, Ordering::Release);
                }))
                .map_err(|e| storage_error(format!("register SQLite rollback hook: {e}")))?;
        }
        let query_conn = open_read_only(db_path)?;
        let export_reader = PhoenixDb::open_reader(db_path)?;
        let hydrate_conns = [
            Mutex::new(open_read_only(db_path)?),
            Mutex::new(open_read_only(db_path)?),
            Mutex::new(open_read_only(db_path)?),
            Mutex::new(open_read_only(db_path)?),
        ];
        let dv_conn = open_read_only(db_path)?;
        let thumb_sync_conn = open_read_only(db_path)?;
        let aux_conn = open_read_only(db_path)?;
        let interrupt = query_conn.get_interrupt_handle();
        // Keep the prepared location if a drive disappears during launch.
        // Falling back to a legacy layout here would redirect uploads.
        let library_root = layout.library_root.clone();
        let library_name = library_root
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                db_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Suzaku")
                    .to_string()
            });
        #[cfg(not(test))]
        let drive = library_root.as_deref().map(phoenix_db::layout::drive_info);
        #[cfg(test)]
        let drive = None;
        let uploads_present = layout.uploads_dir().is_dir();
        // Initialize the local fast QOI tile cache (machine-local) and the persistent thumb /
        // folder cover indices (in the library's data folder, never in Eagle's own files).
        let (thumb_index_path, initial_resolved, folder_cover_index_path, initial_folder_covers) = {
            #[cfg(not(test))]
            {
                if layout.portable && !layout.data_dir.is_dir() {
                    return Err(storage_error(
                        "Reconnect the drive containing this library.".into(),
                    ));
                }
                crate::assets::init_disk_tile_cache(layout.cache_dir.join("fast_tiles"));
                let idx_path = layout.data_dir.join("thumb_paths.idx");
                let loaded = crate::fast_tile_cache::load_thumb_path_index(&idx_path);
                let fc_path = layout.data_dir.join("folder_covers.idx");
                let fc_loaded = crate::fast_tile_cache::load_folder_cover_index(&fc_path);
                (Some(idx_path), loaded, Some(fc_path), fc_loaded)
            }
            #[cfg(test)]
            {
                (None, HashMap::new(), None, HashMap::new())
            }
        };
        let initial_dv = Self::data_version_of(&dv_conn);
        let initial_writer_dv = Self::data_version_of(db.conn());
        let (initial_max_mod, initial_watermark_ids, initial_item_count, initial_max_item_id) =
            Self::read_thumb_watermark(&thumb_sync_conn);
        let lib = Self {
            db: Mutex::new(db),
            writer_commits,
            local_cardinality_commits,
            bookkeeping_commits: AtomicU64::new(0),
            bookkeeping_in_flight: AtomicUsize::new(0),
            writer_patience_ms: AtomicU64::new(WRITER_PATIENCE.as_millis() as u64),
            text_chunk_rows: std::sync::atomic::AtomicUsize::new(actions_support::TEXT_CHUNK),
            #[cfg(test)]
            text_chunk_hook: Mutex::new(None),
            query_conn: Mutex::new(query_conn),
            export_reader: Mutex::new(export_reader),
            hydrate_conns,
            hydrate_rr: std::sync::atomic::AtomicUsize::new(0),
            thumb_index_path,
            folder_cover_index_path,
            dv_conn: Mutex::new(dv_conn),
            thumb_sync_conn: Mutex::new(thumb_sync_conn),
            aux_conn: Mutex::new(aux_conn),
            db_path: db_path.to_path_buf(),
            canonical_db_path: std::fs::canonicalize(db_path).ok(),
            library_root,
            library_name,
            eagle_sync_gate: eagle_sync::gate_for(db_path),
            #[cfg(not(test))]
            _snapshot_worker: Self::snapshot_fallback(&layout),
            #[cfg(not(test))]
            _backup_worker: Self::backup_fallback(&layout),
            layout,
            drive,
            uploads_present: std::sync::atomic::AtomicBool::new(uploads_present),
            path_hints: Mutex::new(HashMap::new()),
            resolved_thumbs: Mutex::new(initial_resolved),
            thumb_modified_stamps: Mutex::new(HashMap::new()),
            foreign_thumb_sync: Mutex::new(ForeignThumbSyncState {
                data_version: initial_dv,
                writer_dv: initial_writer_dv,
                writer_commits: 0,
                cardinality_commits: 0,
                last_checked_modified_at_ms: initial_max_mod,
                watermark_ids: initial_watermark_ids,
                item_count: initial_item_count,
                max_item_id: initial_max_item_id,
            }),
            opened_at: std::time::Instant::now(),
            last_thumb_dv_probe_ms: AtomicU64::new(0),
            foreign_thumb_sync_running: AtomicBool::new(false),
            foreign_thumb_sync_target_dv: AtomicI64::new(initial_dv),
            #[cfg(test)]
            thumb_dv_probe_count: AtomicU64::new(0),
            #[cfg(test)]
            foreign_commit_triggers: AtomicU64::new(0),
            #[cfg(test)]
            board_disk_probe_count: AtomicU64::new(0),
            read_only_mode: AtomicBool::new(false),
            exif_backfill_running: AtomicBool::new(false),
            exif_backfill_again: AtomicBool::new(false),
            exif_unlocked_folders: Mutex::new(HashSet::new()),
            exif_backfill_waiters: Mutex::new(Vec::new()),
            exif_failed: Mutex::new(HashMap::new()),
            exif_read_only_rows: Mutex::new(HashMap::new()),
            ocr_state: ocr_backfill::new_ocr_state(),
            siglip2_state: crate::siglip2::backfill::new_siglip2_state(),
            resolved_folder_covers: Mutex::new(initial_folder_covers),
            folder_names: Mutex::new(HashMap::new()),
            catalog: Arc::new(RwLock::new(None)),
            catalog_building: Arc::new(AtomicBool::new(false)),
            phash_backfill_running: AtomicBool::new(false),
            phash_mih_cache: Mutex::new(None),
            phash_failed: Mutex::new(HashSet::new()),
            catalog_build_signal: Arc::new((Mutex::new(()), Condvar::new())),
            #[cfg(test)]
            sql_snapshot_scans: std::sync::atomic::AtomicUsize::new(0),
            smart_view_rewarm_pending: Arc::new(AtomicBool::new(false)),
            interrupt,
            query_running: Mutex::new(false),
            eagle_sync_cache: Mutex::new(eagle_sync::SyncCache::default()),
            eagle_cache_stale: AtomicBool::new(false),
            eagle_refresh: eagle_sync::CatalogRefresh::default(),
            foreign_commits: ForeignCommits::default(),
            recheck: Mutex::new(None),
        };
        #[cfg(not(test))]
        {
            lib.spawn_catalog_build();
        }
        Ok(lib)
    }

    /// Synchronizes Desktop's Read-Only Mode with background and lazy EXIF indexing paths.
    pub fn set_read_only_mode(&self, read_only: bool) {
        self.read_only_mode.store(read_only, Ordering::Release);
        if !read_only {
            self.exif_read_only_rows
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    /// Returns `true` while Desktop Read-Only Mode is active for this library handle.
    pub fn is_read_only(&self) -> bool {
        self.read_only_mode.load(Ordering::Acquire)
    }

    fn data_version_of(conn: &rusqlite::Connection) -> i64 {
        conn.query_row("PRAGMA data_version;", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    }

    /// O(log N) watermark probe using separate single-aggregate `MAX(...)` queries so SQLite
    /// hits `idx_items_modified_at` and the `items` PK B-tree in 1 seek each (no table scan).
    fn read_thumb_watermark_fast(
        conn: &rusqlite::Connection,
    ) -> (i64, Option<HashSet<ItemId>>, i64) {
        let max_mod = conn
            .query_row("SELECT MAX(modified_at_ms) FROM items", [], |r| {
                Ok(r.get::<_, Option<i64>>(0)?.unwrap_or(-1))
            })
            .unwrap_or(-1);
        let max_id = conn
            .query_row("SELECT MAX(id) FROM items", [], |r| {
                Ok(r.get::<_, Option<i64>>(0)?.unwrap_or(0))
            })
            .unwrap_or(0);
        if max_mod < 0 {
            return (-1, Some(HashSet::new()), max_id);
        }
        let limit = (SURGICAL_THUMB_INVALIDATION_LIMIT + 1) as i64;
        let ids: rusqlite::Result<Vec<ItemId>> = conn
            .prepare_cached("SELECT id FROM items WHERE modified_at_ms = ?1 LIMIT ?2")
            .and_then(|mut stmt| {
                let rows =
                    stmt.query_map(params![max_mod, limit], |r| Ok(ItemId(r.get::<_, u32>(0)?)))?;
                rows.collect()
            });
        let watermark_ids = match ids {
            Ok(v) if v.len() <= SURGICAL_THUMB_INVALIDATION_LIMIT => Some(v.into_iter().collect()),
            _ => None,
        };
        (max_mod, watermark_ids, max_id)
    }

    fn read_thumb_watermark(
        conn: &rusqlite::Connection,
    ) -> (i64, Option<HashSet<ItemId>>, i64, i64) {
        let (max_mod, watermark_ids, max_id) = Self::read_thumb_watermark_fast(conn);
        let item_count = conn
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0);
        (max_mod, watermark_ids, item_count, max_id)
    }

    pub(crate) fn current_data_version(&self) -> i64 {
        let conn = self.dv_conn.lock().unwrap_or_else(|e| e.into_inner());
        Self::data_version_of(&conn)
    }

    /// Non-blocking `PRAGMA data_version` read for UI-thread hot paths (`cached_folder_covers`,
    /// `try_fast_snapshot_sync`). `dv_conn` only ever runs `PRAGMA data_version` (~5 µs), so
    /// `try_lock` succeeds immediately except during a microsecond overlap.
    fn try_current_data_version(&self) -> Option<i64> {
        let conn = match self.dv_conn.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(Self::data_version_of(&conn))
    }

    /// Locks the writer connection for a write once SQLite's write lock is free to take: when
    /// another process (the daemon) holds it, waits with the mutex *released* (a short probe,
    /// then a short sleep, repeat) instead of blocking every other user of this connection
    /// behind SQLite's 5 s busy timeout, the way `empty_trash_attempt` does. After
    /// [`WRITER_PATIENCE`] it gives up with a "library is busy" error instead of letting the
    /// write wait a second full busy timeout.
    pub(crate) fn lock_writer_ready(
        &self,
    ) -> phoenix_core::Result<std::sync::MutexGuard<'_, PhoenixDb>> {
        let started = std::time::Instant::now();
        loop {
            let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
            let conn = db.conn();
            let normal: u32 = conn
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .unwrap_or(5_000);
            let _ = conn.busy_timeout(std::time::Duration::ZERO);
            let free = conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK").is_ok();
            let _ = conn.busy_timeout(std::time::Duration::from_millis(u64::from(normal)));
            let patience =
                std::time::Duration::from_millis(self.writer_patience_ms.load(Ordering::Relaxed));
            if free {
                return Ok(db);
            }
            if started.elapsed() >= patience {
                // Waiting on: another process (the daemon, the CLI) holds the write lock. A
                // second full busy-timeout wait here would stall the caller (often the UI
                // thread) for twice the patience, so the write fails now and says why.
                return Err(storage_err(format!("{WRITER_BUSY_MESSAGE}; try again")));
            }
            drop(db);
            std::thread::sleep(WRITER_RETRY_PAUSE);
        }
    }

    /// Starts an `IMMEDIATE` write transaction and reads both `data_version`s once SQLite's write
    /// lock is held, so no other connection (the daemon) can have committed between those reads
    /// and our own commit. The returned [`WriteStamp`] is what every catalog patch
    /// ([`Self::with_catalog_mut`], [`Self::restamp_catalog_own_commit`]) needs: the catalog's
    /// version before the write (read before the lock, a foreign commit that landed in between
    /// would be folded into the catalog's version stamp and hidden from it) and the writer
    /// connection's own version, the proof that nothing foreign commits alongside ours.
    pub(crate) fn begin_write<'a>(
        &self,
        conn: &'a mut rusqlite::Connection,
    ) -> phoenix_core::Result<(rusqlite::Transaction<'a>, WriteStamp)> {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        let stamp = WriteStamp {
            pre_dv: self.current_data_version(),
            writer_dv: Self::data_version_of(&tx),
            commits_at_start: self.catalog_visible_commits(),
            own_commits: 1,
        };
        Ok((tx, stamp))
    }

    /// The [`WriteStamp`] of a write whose transaction the callee opens itself (the op log's
    /// `apply_and_stamp` / `undo_and_stamp`), taken under the writer mutex `db` right before it.
    /// Unlike [`Self::begin_write`] these reads happen before SQLite's write lock is held, which
    /// is still safe: the writer connection's own version is read first, so any commit by
    /// another process after it (before our `BEGIN` or beside our commit) moves it and fails the
    /// seal, and a commit before it is already in `pre_dv`, which then no longer matches the
    /// catalog's stamp. Either way the catalog is left stale, never patched over a foreign write.
    pub(crate) fn stamp_before_own_transaction(&self, db: &PhoenixDb) -> WriteStamp {
        let writer_dv = Self::data_version_of(db.conn());
        let pre_dv = self.current_data_version();
        let commits_at_start = self.catalog_visible_commits();
        WriteStamp {
            pre_dv,
            writer_dv,
            commits_at_start,
            own_commits: 1,
        }
    }

    /// [`Self::seal_commit`] right after a commit made under the writer mutex `db`, the way the
    /// palette backfill seals its own: the catalog's version is read first, the checks second.
    pub(crate) fn seal_own_commit(&self, db: &PhoenixDb, stamp: WriteStamp) -> Option<i64> {
        run_commit_hook();
        let post_dv = self.current_data_version();
        self.seal_commit(db, stamp, post_dv)
    }

    /// The catalog's version right after our commit, or `None` when another commit may be in
    /// the database too (so the catalog must not be stamped as current).
    ///
    /// Two checks, because two kinds of commit can interleave. SQLite reports a connection only
    /// the commits of *other* connections, so the writer connection's `data_version` moving
    /// since [`Self::begin_write`] means another process committed, however many commits that
    /// was and however they merged into one step on the catalog's connection. A commit of
    /// another thread through the *same* writer connection (an import, Empty Trash, the Eagle
    /// sync) never moves it: the writer-commit counter catches those (it must have moved by
    /// exactly the commits the stamped write made itself). Order matters: the catalog's version
    /// is read first, the checks second, so a commit landing between them is seen by the
    /// checks. The SQLite write lock is released at COMMIT, not when the caller drops its mutex
    /// guard: a foreign commit can land right after ours. Takes the writer mutex briefly: call
    /// it after dropping the guard, or use [`Self::seal_commit`] while holding it.
    pub(crate) fn own_commit_post_dv(&self, stamp: WriteStamp) -> Option<i64> {
        run_commit_hook();
        // The version is read with the writer mutex held: no commit through this connection
        // (a palette-backfill step) can land between it and the checks, so the catalog is
        // never stamped at a version one bookkeeping commit old. Foreign commits are still
        // caught: the version is read first, the checks second.
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let post = self.current_data_version();
        self.seal_commit(&db, stamp, post)
    }

    /// [`Self::own_commit_post_dv`] for a caller that already holds the writer mutex and read
    /// `post_dv` (the catalog connection's version) after its commit.
    pub(crate) fn seal_commit(
        &self,
        db: &PhoenixDb,
        stamp: WriteStamp,
        post_dv: i64,
    ) -> Option<i64> {
        let alone = !Self::writer_saw_foreign_commit(db, stamp.writer_dv)
            && self.catalog_visible_commits() == stamp.commits_at_start + stamp.own_commits;
        if alone {
            self.note_sealed_local_commit(
                stamp.pre_dv,
                post_dv,
                stamp.writer_dv,
                stamp.own_commits == 0,
            );
            Some(post_dv)
        } else {
            None
        }
    }

    /// Advances `foreign_thumb_sync` across a proven local-only desktop commit so local edits
    /// (including bulk ratings, tags, folders, or trashing) never trigger foreign eviction of
    /// `resolved_thumbs`.
    ///
    /// - Bookkeeping commits (`is_bookkeeping == true`, e.g. EXIF/pHash/palette backfills and undo
    ///   journal writes) never modify `items.modified_at_ms` or row cardinality, so they advance
    ///   the stamp in O(1) with ZERO SQLite queries.
    /// - Regular UPDATE commits (ratings, tags, folders, renames, trash) never change `items`
    ///   cardinality, so they only run O(log N) `MAX(modified_at_ms)` / `MAX(id)` seeks on
    ///   `thumb_sync_conn` (never `dv_conn`, never `SELECT COUNT(*)`).
    /// - Only commits that inserted/deleted rows in `items` refresh `item_count` (on
    ///   `thumb_sync_conn`, never `dv_conn`).
    fn note_sealed_local_commit(
        &self,
        pre_dv: i64,
        post_dv: i64,
        writer_dv: i64,
        is_bookkeeping: bool,
    ) {
        let own = self.writer_commits.load(Ordering::SeqCst);
        let card_commits = self.local_cardinality_commits.load(Ordering::Acquire);
        let mut sync = self
            .foreign_thumb_sync
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if sync.data_version != pre_dv || sync.writer_dv != writer_dv {
            return;
        }
        if is_bookkeeping && card_commits == sync.cardinality_commits {
            sync.data_version = post_dv;
            sync.writer_commits = own;
            let now_ms = self.opened_at.elapsed().as_millis() as u64 + 1;
            self.last_thumb_dv_probe_ms.store(now_ms, Ordering::Release);
            return;
        }
        let cardinality_changed = card_commits != sync.cardinality_commits;
        let (max_mod, wm_ids, maybe_count, max_id) = {
            let conn = self
                .thumb_sync_conn
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if cardinality_changed {
                let (m, ids, count, mid) = Self::read_thumb_watermark(&conn);
                (m, ids, Some(count), mid)
            } else {
                let (m, ids, mid) = Self::read_thumb_watermark_fast(&conn);
                (m, ids, None, mid)
            }
        };
        sync.data_version = post_dv;
        sync.writer_commits = own;
        sync.cardinality_commits = card_commits;
        sync.last_checked_modified_at_ms = max_mod;
        sync.watermark_ids = wm_ids;
        if let Some(count) = maybe_count {
            sync.item_count = count;
        }
        sync.max_item_id = max_id;
        let now_ms = self.opened_at.elapsed().as_millis() as u64 + 1;
        self.last_thumb_dv_probe_ms.store(now_ms, Ordering::Release);
    }

    /// Guards the narrow commit-to-restamp window of a bookkeeping write so concurrent
    /// `with_fresh_catalog_dv` callers never mistake our own bookkeeping commit for a foreign one.
    pub(crate) fn begin_bookkeeping_commit(&self) -> BookkeepingCommitGuard<'_> {
        self.bookkeeping_in_flight.fetch_add(1, Ordering::SeqCst);
        BookkeepingCommitGuard {
            counter: &self.bookkeeping_in_flight,
        }
    }

    /// Runs `f` with backfill WAL pragmas (`wal_autocheckpoint = 0`, and `synchronous = NORMAL`
    /// in WAL mode) and restores the previous settings unconditionally (including on error or
    /// panic/unwind) via an RAII drop guard so backfill commits never stall holding the writer
    /// mutex on an inline WAL checkpoint or leave `self.db` degraded.
    pub(crate) fn with_backfill_pragmas<T>(
        db: &mut PhoenixDb,
        f: impl FnOnce(&mut PhoenixDb) -> T,
    ) -> T {
        struct BackfillPragmaGuard<'a> {
            db: &'a mut PhoenixDb,
            prior_autocheckpoint: i64,
            prior_synchronous: Option<i64>,
        }
        impl Drop for BackfillPragmaGuard<'_> {
            fn drop(&mut self) {
                let restore = match self.prior_synchronous {
                    Some(sync) => format!(
                        "PRAGMA wal_autocheckpoint = {}; PRAGMA synchronous = {sync}",
                        self.prior_autocheckpoint
                    ),
                    None => format!("PRAGMA wal_autocheckpoint = {}", self.prior_autocheckpoint),
                };
                let _ = self.db.conn().execute_batch(&restore);
            }
        }

        let prior_autocheckpoint: i64 = db
            .conn()
            .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
            .unwrap_or(1000);
        let wal = db
            .conn()
            .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .is_ok_and(|mode| mode.eq_ignore_ascii_case("wal"));
        let prior_synchronous = wal.then(|| {
            db.conn()
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap_or(2)
        });
        let _ = db.conn().execute_batch(backfill_pragmas(wal));
        let guard = BackfillPragmaGuard {
            db,
            prior_autocheckpoint,
            prior_synchronous,
        };
        f(guard.db)
    }

    /// Runs `write` in a bookkeeping transaction (which touches nothing `FastCatalog` indexes).
    /// When `write` returns `(true, value)`, commits the transaction, bumps `bookkeeping_commits`,
    /// seals the commit without any SQL watermark scans, and atomically restamps `self.catalog`
    /// under a shared read lock before clearing `bookkeeping_in_flight`.
    /// When `write` returns `(false, value)`, rolls back cleanly without bumping counters.
    pub(crate) fn run_bookkeeping_tx<T>(
        &self,
        db: &mut PhoenixDb,
        write: impl FnOnce(&rusqlite::Transaction<'_>) -> phoenix_core::Result<(bool, T)>,
    ) -> phoenix_core::Result<(T, std::time::Duration)> {
        let (tx, stamp) = self.begin_write(db.conn_mut())?;
        let (should_commit, value) = write(&tx)?;
        if !should_commit {
            drop(tx);
            return Ok((value, std::time::Duration::ZERO));
        }
        let stamp = stamp.spanning(0);
        let _in_flight = self.begin_bookkeeping_commit();
        let committing = std::time::Instant::now();
        tx.commit().map_err(storage_err)?;
        // Still under the writer mutex: no other write can read the counters in between.
        self.bookkeeping_commits.fetch_add(1, Ordering::SeqCst);
        let commit = committing.elapsed();
        run_commit_hook();
        let post_dv = self.current_data_version();
        let own = self.seal_commit(db, stamp, post_dv);
        // Restamp under `catalog.read()` + `AtomicI64::compare_exchange` BEFORE clearing
        // `bookkeeping_in_flight`, closing the race window completely.
        self.restamp_after_bookkeeping(stamp, own);
        Ok((value, commit))
    }

    /// Commits through the writer connection that may change what the catalog indexes: all of
    /// them minus the bookkeeping ones. Read under the writer mutex (both counters move only
    /// while it is held), so the difference is consistent.
    fn catalog_visible_commits(&self) -> u64 {
        self.writer_commits
            .load(Ordering::SeqCst)
            .saturating_sub(self.bookkeeping_commits.load(Ordering::SeqCst))
    }

    /// Runs `write` in one transaction on the writer connection as a bookkeeping commit: it must
    /// change nothing the catalog indexes (the undo journal), so the warm catalog stays valid.
    pub(crate) fn bookkeeping_write(
        &self,
        write: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<()>,
    ) -> phoenix_core::Result<()> {
        let mut db = self.lock_writer_ready()?;
        let _ = self.run_bookkeeping_tx(&mut db, |tx| {
            write(tx).map_err(storage_err)?;
            Ok((true, ()))
        })?;
        Ok(())
    }

    /// Fills `item_palettes.exact_bin` / `hue_bucket` (the indexed colour-filter keys, schema v9)
    /// for up to `batch` rows that have none yet; returns how many it filled. Derived data in
    /// Suzaku's own database only: the same classification the catalog and the SQL fallback use
    /// for a swatch, computed once. A bookkeeping write, so the warm catalog stays valid.
    pub fn backfill_palette_keys(&self, batch: usize) -> phoenix_core::Result<usize> {
        self.backfill_palette_step(batch, PALETTE_BACKFILL_BUDGET)
            .map(|step| step.filled)
    }

    /// One time-boxed backfill transaction: at most `batch` rows, and it stops taking more once
    /// `budget` has elapsed since the writer lock was acquired, so the lock is held for a few
    /// milliseconds however large the library is.
    ///
    /// The rows are found through `idx_item_palettes_exact_bin` (its NULLs come first), their keys
    /// computed here and written by primary key in the order of the new key. That order is the
    /// point: the two key indexes are keyed by the value being written, so rows written in
    /// primary-key order dirty one random leaf page per row in each (hundreds of pages, a
    /// commit of megabytes), while rows grouped by key land in the few leaves of their bins. The
    /// first implementation (one `UPDATE … WHERE (item_id, rank) IN (SELECT … LIMIT 20000)`)
    /// held the lock for seconds per batch on a 1.5M-row table.
    fn backfill_palette_step(
        &self,
        batch: usize,
        budget: std::time::Duration,
    ) -> phoenix_core::Result<BackfillStep> {
        if self.is_read_only() {
            return Ok(BackfillStep {
                filled: 0,
                held: std::time::Duration::ZERO,
                #[cfg(test)]
                commit: std::time::Duration::ZERO,
            });
        }
        let mut db = self.lock_writer_ready()?;
        if self.is_read_only() {
            return Ok(BackfillStep {
                filled: 0,
                held: std::time::Duration::ZERO,
                #[cfg(test)]
                commit: std::time::Duration::ZERO,
            });
        }
        let locked_at = std::time::Instant::now();
        // SQLite checkpoints the WAL inside the commit that crosses its size threshold, with the
        // write lock held: on a big WAL that is a multi-second stall. The backfill commits skip
        // it; `run_palette_backfill` checkpoints from its own connection, off the write lock.
        let written = Self::with_backfill_pragmas(&mut db, |db| {
            self.backfill_palette_write(db, batch, budget, locked_at)
        });
        let (filled, _commit) = written?;
        let held = locked_at.elapsed();
        Ok(BackfillStep {
            filled,
            held,
            #[cfg(test)]
            commit: _commit,
        })
    }

    /// The transaction of [`Self::backfill_palette_step`]: `(rows filled, commit duration)`.
    fn backfill_palette_write(
        &self,
        db: &mut PhoenixDb,
        batch: usize,
        budget: std::time::Duration,
        locked_at: std::time::Instant,
    ) -> phoenix_core::Result<(usize, std::time::Duration)> {
        self.run_bookkeeping_tx(db, |tx| {
            let mut filled = 0usize;
            // (new exact bin, new hue bucket, item id, rank)
            let mut rows: Vec<(i64, i64, i64, i64)> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT item_id, rank, r, g, b, oklab_bin FROM item_palettes \
                         WHERE exact_bin IS NULL LIMIT ?1",
                    )
                    .map_err(storage_err)?;
                stmt.query_map([batch as i64], |r| {
                    let (bin, bucket) = palette_keys_of(r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?);
                    Ok((bin, bucket, r.get(0)?, r.get(1)?))
                })
                .map_err(storage_err)?
                .collect::<Result<_, _>>()
                .map_err(storage_err)?
            };
            rows.sort_unstable();
            let mut update = tx
                .prepare_cached(
                    "UPDATE item_palettes SET exact_bin = ?1, hue_bucket = ?2 \
                     WHERE item_id = ?3 AND rank = ?4 AND exact_bin IS NULL",
                )
                .map_err(storage_err)?;
            for (n, row) in rows.iter().enumerate() {
                if n % 16 == 15 && locked_at.elapsed() >= budget {
                    break;
                }
                filled += update
                    .execute(params![row.0, row.1, row.2, row.3])
                    .map_err(storage_err)?;
            }
            Ok((filled > 0, filled))
        })
    }

    /// Fills the palette keys in the background, one small transaction at a time so the writer
    /// lock is never held for long. Called when a library is attached: rows written since (by
    /// the daemon, the CLI, the Eagle sync) are picked up, and a finished library costs one
    /// indexed probe.
    pub fn spawn_palette_key_backfill(lib: &Arc<Self>) {
        if lib.is_read_only() {
            return;
        }
        let lib = Arc::clone(lib);
        let _ = std::thread::Builder::new()
            .name("suzaku-palette-keys".into())
            .spawn(move || lib.run_palette_backfill(true, |_| {}));
    }

    /// Waits while the fast catalog is being built. The backfill's commits move SQLite's
    /// `data_version`, and a build is stamped with the version it started at: a build that
    /// finished across a backfill commit would be stale on arrival and dropped, minutes of
    /// rebuilds with the grid on SQL. So the backfill starts only once the catalog is warm and
    /// pauses whenever one is being (re)built; its own commits then restamp the warm catalog
    /// ([`Self::restamp_catalog_with`]; the keys are in no part of it).
    fn wait_while_catalog_builds(&self) {
        while self.catalog_building.load(Ordering::Acquire) {
            std::thread::sleep(PALETTE_BACKFILL_BUILD_POLL);
        }
    }

    /// The backfill loop: time-boxed transactions until no unfilled row is left, each followed
    /// by a pause (`idle`: at least twice the lock hold, so the UI's own writes always get in
    /// between batches) and every few by a `PASSIVE` WAL checkpoint from a connection of its
    /// own: it needs no write lock, and it keeps the WAL small now that the backfill's commits
    /// do not checkpoint. A transient failure (the daemon holds the write lock past the busy
    /// timeout) is retried with a growing pause; any other error ends the run, and so does a
    /// long unbroken streak of transient ones. `on_step` sees every transaction.
    pub(crate) fn run_palette_backfill(&self, idle: bool, mut on_step: impl FnMut(&BackfillStep)) {
        if self.is_read_only() {
            return;
        }
        let checkpointer = rusqlite::Connection::open(&self.db_path)
            .ok()
            .inspect(|conn| {
                let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
            });
        let mut rows = PALETTE_BACKFILL_ROWS;
        let mut batches = 0usize;
        let mut failures = 0u32;
        loop {
            if self.is_read_only() {
                break;
            }
            self.wait_while_catalog_builds();
            if idle && crate::assets::is_thumbnail_decode_busy() {
                std::thread::sleep(std::time::Duration::from_millis(200));
                continue;
            }
            let step = match self.backfill_palette_step(rows, PALETTE_BACKFILL_BUDGET) {
                Ok(step) if step.filled > 0 => step,
                Ok(_) => break,
                Err(e)
                    if is_transient_sqlite_error(&e) && failures < PALETTE_BACKFILL_MAX_RETRIES =>
                {
                    failures += 1;
                    let wait = PALETTE_BACKFILL_RETRY_BASE * 2u32.saturating_pow(failures.min(7));
                    std::thread::sleep(wait.min(PALETTE_BACKFILL_RETRY_MAX));
                    continue;
                }
                Err(_) => break,
            };
            failures = 0;
            on_step(&step);
            rows = next_backfill_rows(rows, step.held);
            batches += 1;
            if batches.is_multiple_of(PALETTE_BACKFILL_CHECKPOINT_EVERY)
                && let Some(conn) = &checkpointer
            {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
            }
            if idle {
                std::thread::sleep((step.held * 2).max(PALETTE_BACKFILL_PAUSE));
            }
        }
    }

    /// Drops the warm catalog because a write the catalog cannot trust itself to mirror landed.
    #[cfg(test)]
    pub(crate) fn drop_catalog(&self) {
        let _ = self.catalog.write().map(|mut guard| guard.take().is_some());
    }

    /// Spawns a single background thread to build (or refresh) the in-memory [`FastCatalog`]
    /// using its own read-only SQLite connection so UI startup and queries are never blocked.
    pub fn spawn_catalog_build(&self) {
        if self
            .catalog_building
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        struct FinishCatalogBuild {
            building: Arc<AtomicBool>,
            signal: Arc<(Mutex<()>, Condvar)>,
        }
        impl Drop for FinishCatalogBuild {
            fn drop(&mut self) {
                self.building.store(false, Ordering::Release);
                let _g = self.signal.0.lock().unwrap_or_else(|e| e.into_inner());
                self.signal.1.notify_all();
            }
        }
        let finish = FinishCatalogBuild {
            building: Arc::clone(&self.catalog_building),
            signal: Arc::clone(&self.catalog_build_signal),
        };
        let dv = self.current_data_version();
        let db_path = self.db_path.clone();
        let catalog = Arc::clone(&self.catalog);
        let spawned = std::thread::Builder::new()
            .name("suzaku-fast-catalog".into())
            .spawn(move || {
                let _finish = finish;
                let built =
                    open_read_only(&db_path).and_then(|conn| FastCatalog::build_from_conn(&conn));
                if let Ok(cat) = built {
                    // Every smart view is cached before the catalog goes live, so the very
                    // first click on All / Recent / Unsorted / Favorites / Untagged / Trash is
                    // one `Arc::clone`.
                    let warmed = cat.prewarm_smart_views();
                    build_lookups(&warmed);
                    *catalog.write().unwrap_or_else(|e| e.into_inner()) =
                        Some((AtomicI64::new(dv), cat));
                }
            });
        if spawned.is_err() {
            // `finish` was moved into the closure and dropped on spawn failure, which already
            // cleared `catalog_building` and notified waiters.
        }
    }

    /// `true` while a background [`FastCatalog`] build is in flight.
    pub fn is_catalog_building(&self) -> bool {
        self.catalog_building.load(Ordering::Acquire)
    }

    /// Blocks until the in-flight [`FastCatalog`] build finishes (or `cancel` is triggered).
    /// Used by the background query worker after painting the first page so startup does not
    /// launch a competing 1.5M-row SQLite snapshot scan while `FastCatalog` is scanning `items`.
    pub fn wait_for_catalog_build(&self, cancel: Option<&QueryCancel>) {
        if !self.is_catalog_building() {
            return;
        }
        let (lock, cvar) = &*self.catalog_build_signal;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.catalog_building.load(Ordering::Acquire) {
            if cancel.is_some_and(QueryCancel::cancelled) {
                break;
            }
            let (next, _) = cvar
                .wait_timeout(guard, std::time::Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    #[cfg(test)]
    pub(crate) fn sql_snapshot_scans(&self) -> usize {
        self.sql_snapshot_scans.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn set_catalog_building_for_test(&self, building: bool) {
        self.catalog_building.store(building, Ordering::Release);
        if !building {
            let _g = self
                .catalog_build_signal
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.catalog_build_signal.1.notify_all();
        }
    }

    #[cfg(test)]
    pub(crate) fn install_fresh_catalog_for_test(&self, cat: FastCatalog) {
        let dv = self.current_data_version();
        *self.catalog.write().unwrap_or_else(|e| e.into_inner()) = Some((AtomicI64::new(dv), cat));
    }

    /// Runs `f` with the in-memory [`FastCatalog`] if and only if it is loaded AND its stamped
    /// SQLite `PRAGMA data_version` (always read from `dv_conn`) matches `cur_dv`.
    pub(crate) fn with_fresh_catalog_dv<R>(
        &self,
        cur_dv: i64,
        f: impl FnOnce(&FastCatalog) -> R,
    ) -> Option<R> {
        self.with_fresh_catalog_dv_inner(cur_dv, false, f)
    }

    /// Non-blocking variant of [`Self::with_fresh_catalog`] for UI-thread hot paths
    /// (`cached_folder_covers`, `try_fast_snapshot_sync`): uses `try_lock` on `dv_conn` and
    /// `try_read` / `try_write` on `self.catalog` so the UI thread can never stall on contention.
    pub(crate) fn with_fresh_catalog_nonblocking<R>(
        &self,
        f: impl FnOnce(&FastCatalog) -> R,
    ) -> Option<R> {
        let cur_dv = self.try_current_data_version()?;
        self.with_fresh_catalog_dv_inner(cur_dv, true, f)
    }

    fn with_fresh_catalog_dv_inner<R>(
        &self,
        mut cur_dv: i64,
        nonblocking: bool,
        f: impl FnOnce(&FastCatalog) -> R,
    ) -> Option<R> {
        {
            let guard = if nonblocking {
                match self.catalog.try_read() {
                    Ok(g) => g,
                    Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => return None,
                }
            } else {
                self.catalog.read().unwrap_or_else(|e| e.into_inner())
            };
            let (dv, cat) = guard.as_ref()?;
            let mut dv_now = dv.load(Ordering::Acquire);
            // If our own concurrent commit advanced `dv` *after* the caller read `cur_dv`, the
            // catalog is newer than `cur_dv` (not stale!). Refresh `cur_dv` from the leaf
            // `dv_conn` (~5 µs) before deciding freshness.
            for _ in 0..4 {
                if dv_now == cur_dv {
                    self.foreign_commits.fresh(cur_dv);
                    return Some(f(cat));
                }
                if dv_now > cur_dv {
                    cur_dv = if nonblocking {
                        self.try_current_data_version()?
                    } else {
                        self.current_data_version()
                    };
                    dv_now = dv.load(Ordering::Acquire);
                    continue;
                }
                break;
            }
            if dv_now == cur_dv {
                self.foreign_commits.fresh(cur_dv);
                return Some(f(cat));
            }
            if dv_now > cur_dv {
                // Still racing behind rapid own commits; don't misclassify as foreign.
                return None;
            }
            // Bookkeeping commits (EXIF / pHash / palette backfills, undo journal) increment
            // `bookkeeping_in_flight` BEFORE `tx.commit()` and clear it AFTER updating `dv`.
            // If one is mid-commit, never mistake its `data_version` bump for a foreign commit.
            if self.bookkeeping_in_flight.load(Ordering::SeqCst) > 0 {
                return None;
            }
            // Re-check `dv` after observing `bookkeeping_in_flight == 0`: if a bookkeeping commit
            // finished its restamp between our first read of `dv` and checking `in_flight`, we
            // are guaranteed to see the updated `dv` here.
            let dv_recheck = dv.load(Ordering::SeqCst);
            if dv_recheck == cur_dv {
                self.foreign_commits.fresh(cur_dv);
                return Some(f(cat));
            }
            if dv_recheck > cur_dv {
                return None;
            }
        }
        // A burst of Eagle sync writes rebuilds the catalog once it settles (or every few
        // seconds at most): until then keep the stale one instead of dropping it and
        // rebuilding on every query. The caller answers from SQLite meanwhile.
        self.on_foreign_commit(cur_dv);
        if self.eagle_refresh.holds_catalog() {
            return None;
        }
        // The same for a burst of commits by another process (see `ForeignCommits`).
        match self.foreign_commits.hold(cur_dv) {
            Hold::Keep { arm } => {
                if arm {
                    self.arm_catalog_recheck();
                }
                return None;
            }
            Hold::Release => {}
        }
        // Re-check under write lock to avoid TOCTOU wiping a brand-new catalog!
        let mut stale = false;
        {
            let mut guard = if nonblocking {
                match self.catalog.try_write() {
                    Ok(g) => g,
                    Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => return None,
                }
            } else {
                self.catalog.write().unwrap_or_else(|e| e.into_inner())
            };
            if let Some((dv, _)) = guard.as_mut()
                && *dv.get_mut() < cur_dv
            {
                *guard = None;
                stale = true;
            }
        }
        if stale {
            self.request_catalog_rebuild();
        }
        None
    }

    /// Starts the background rebuild of the catalog (counted instead in tests, which never
    /// spawn it).
    fn request_catalog_rebuild(&self) {
        #[cfg(test)]
        self.foreign_commits.rebuilds.fetch_add(1, Ordering::SeqCst);
        #[cfg(not(test))]
        self.spawn_catalog_build();
    }

    /// Lets a held catalog release itself without waiting for the next query: about
    /// [`ForeignCommits::QUIET`] after a hold begins, a helper thread (never the UI thread)
    /// re-checks `data_version` through the same freshness path a query takes, and wakes the UI
    /// afterwards so it asks again. If commits are still arriving the check re-arms itself.
    /// Needs [`Self::enable_catalog_recheck`]; without it only queries release the catalog.
    fn arm_catalog_recheck(&self) {
        #[cfg(not(test))]
        {
            let Some((weak, waker)) = self
                .recheck
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            else {
                self.foreign_commits.disarm();
                return;
            };
            let spawned = std::thread::Builder::new()
                .name("suzaku-catalog-recheck".into())
                .spawn(move || {
                    std::thread::sleep(
                        ForeignCommits::QUIET + std::time::Duration::from_millis(100),
                    );
                    if let Some(lib) = weak.upgrade() {
                        lib.recheck_catalog();
                        if let Some(waker) = waker {
                            waker();
                        }
                    }
                });
            if spawned.is_err() {
                self.foreign_commits.disarm();
            }
        }
    }

    /// The one-shot re-check of a held catalog (see [`Self::arm_catalog_recheck`]): the same
    /// check a query makes, so it releases and rebuilds if the commits stopped, or holds and
    /// arms the next re-check if they did not.
    pub(crate) fn recheck_catalog(&self) {
        self.foreign_commits.disarm();
        let dv = self.current_data_version();
        let _ = self.with_fresh_catalog_dv(dv, |_| ());
    }

    /// Wires the one-shot re-check of a held catalog: `lib` is the shared handle the helper
    /// thread upgrades, `waker` wakes the UI once it has run.
    pub fn enable_catalog_recheck(lib: &Arc<Self>, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lib.recheck.lock().unwrap_or_else(|e| e.into_inner()) = Some((Arc::downgrade(lib), waker));
    }

    pub(crate) fn with_fresh_catalog<R>(&self, f: impl FnOnce(&FastCatalog) -> R) -> Option<R> {
        let cur_dv = self.current_data_version();
        self.with_fresh_catalog_dv(cur_dv, f)
    }

    /// The `data_version` the warm catalog is stamped with (`None` while it is not loaded). It
    /// moves whenever the catalog is rebuilt or patched, so anything derived from the catalog
    /// (the Smart Folder counts) can be refreshed exactly when it changes.
    pub fn catalog_stamp(&self) -> Option<i64> {
        // A patch can hold the write lock. The next poll will retry.
        self.catalog
            .try_read()
            .ok()?
            .as_ref()
            .map(|(dv, _)| dv.load(Ordering::Acquire))
    }

    /// The number of items `query` matches, answered from the warm catalog only (`None` while it
    /// is cold or stale: a count must never take the shared SQL query connection from the UI).
    pub fn catalog_match_count(&self, query: &LiveQuery) -> Option<u32> {
        if crate::fast_catalog::needs_sql_manual_order(query)
            || !query.extra.url_text.is_empty()
            || !query.extra.note_text.is_empty()
            || !query.extra.exif.is_empty()
            || Self::unresolved_text_hits(query)
            || {
                let q = crate::fast_catalog::search_free_text(&query.search);
                let q = q.trim();
                (q.chars().count() >= 3 && query.extra.scope.uses_fts())
                    || (!q.is_empty() && query.extra.scope.ocr_text)
            }
        {
            // Needs SQLite (manual folder order, URL / note text, EXIF / GPS, full-text search).
            return None;
        }
        // Counted from the match set alone (no ordering, no id lookup, nothing cached): the catalog's
        // read lock is held for the filter, not for a full snapshot of every match.
        self.with_fresh_catalog(|cat| cat.count_matches(query))
    }

    /// True once the in-memory [`FastCatalog`] index has finished warming.
    ///
    /// A catalog held stale during another process's burst of commits is not ready: nothing may
    /// read it, and callers that gate on readiness (image search, the settings indicator, cover
    /// refresh) treat it like a cold one until it is rebuilt.
    pub fn is_catalog_ready(&self) -> bool {
        let loaded = self
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        // Only while holding does this read `data_version`: a fresh catalog installed during
        // an episode (a rebuild nobody has queried yet) is ready.
        loaded && (!self.foreign_commits.is_holding() || self.catalog_is_fresh())
    }

    /// Whether the warm catalog matches the database right now (it is loaded and stamped with
    /// the current `data_version`). A catalog that is loaded but stale is *not* fresh: counts
    /// read from it would be wrong, and so are "no answer" results derived from it.
    pub fn catalog_is_fresh(&self) -> bool {
        let dv = self.current_data_version();
        self.catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|(stamp, _)| stamp.load(Ordering::Acquire) == dv)
    }

    /// Applies an incremental mutation to the in-memory [`FastCatalog`] ONLY if its stamped
    /// `data_version` matched `stamp.pre_dv` (no unrelated write happened beforehand) AND our
    /// commit is proven to be the only one since ([`Self::own_commit_post_dv`]). Otherwise the
    /// catalog is left as it is: its stamp no longer matches `data_version`, so nothing reads it,
    /// and the next query releases and rebuilds it once the commits settle (see `ForeignCommits`).
    pub(crate) fn with_catalog_mut(&self, stamp: WriteStamp, edit: impl FnOnce(&mut FastCatalog)) {
        let own_post_dv = self.own_commit_post_dv(stamp);
        self.patch_catalog_sealed(stamp, own_post_dv, edit);
    }

    /// [`Self::with_catalog_mut`] with the own-commit proof already in hand (from
    /// [`Self::seal_own_commit`], taken under the writer mutex). Call it after dropping that
    /// mutex: it takes the catalog's write lock.
    pub(crate) fn patch_catalog_sealed(
        &self,
        stamp: WriteStamp,
        own_post_dv: Option<i64>,
        edit: impl FnOnce(&mut FastCatalog),
    ) {
        let mut edited = false;
        if let Ok(mut guard) = self.catalog.write()
            && let Some((dv, cat)) = guard.as_mut()
            && *dv.get_mut() == stamp.pre_dv
            && let Some(post_dv) = own_post_dv
        {
            edit(cat);
            *dv.get_mut() = post_dv;
            edited = true;
        }
        // Anything else leaves the catalog as it is: it was stale before this write, or another
        // commit landed beside ours. Either way it no longer matches `data_version`, so no
        // query reads it, and the next one releases and rebuilds it (once, after the commits
        // settle) instead of every write starting a rebuild that lands stale.
        if edited {
            self.rewarm_smart_views();
        }
    }

    /// Marks the catalog current after a write that cannot affect it (it indexes nothing the
    /// write touched): no patch, no smart-view rewarm. If the catalog was stale before the
    /// write, or a foreign commit may have landed alongside ours, it is left stale and unread,
    /// and rebuilt once the commits settle (see `ForeignCommits`).
    pub(crate) fn restamp_catalog_or_rebuild(&self, stamp: WriteStamp) {
        let own_post_dv = self.own_commit_post_dv(stamp);
        self.restamp_catalog_with(stamp, own_post_dv);
    }

    /// [`Self::restamp_catalog_or_rebuild`] with the own-commit proof already in hand.
    /// Uses a shared read lock + atomic CAS so restamping never blocks behind catalog queries.
    fn restamp_catalog_with(&self, stamp: WriteStamp, own_post_dv: Option<i64>) {
        if let Some(post_dv) = own_post_dv
            && let Ok(guard) = self.catalog.read()
            && let Some((dv, _)) = guard.as_ref()
        {
            let _ = dv.compare_exchange(stamp.pre_dv, post_dv, Ordering::AcqRel, Ordering::Acquire);
        }
        // A catalog that was stale, or beside which another commit landed, stays as it is (see
        // `with_catalog_mut`): it matches no `data_version`, so it is never read.
    }

    /// [`Self::restamp_catalog_with`] for a bookkeeping commit (palette / EXIF / pHash backfill,
    /// undo journal). Uses a shared read lock + atomic CAS so it never blocks behind concurrent
    /// catalog readers, and updates `foreign_commits.own_move` when the catalog is held stale.
    fn restamp_after_bookkeeping(&self, stamp: WriteStamp, own_post_dv: Option<i64>) {
        if let Some(post_dv) = own_post_dv
            && let Ok(guard) = self.catalog.read()
            && let Some((dv, _)) = guard.as_ref()
            && dv
                .compare_exchange(stamp.pre_dv, post_dv, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            // A held catalog: this commit was ours, not a foreign one, so it must not
            // keep the burst from ever going quiet while the backfill runs.
            self.foreign_commits.own_move(stamp.pre_dv, post_dv);
        }
    }

    /// Re-stamps the catalog for a write whose commit is known to be the only change since
    /// `pre_dv` (read inside the write transaction, after its lock was taken): the catalog is
    /// restamped with `post_dv` only when it was fresh at `pre_dv`. The caller proves "ours
    /// alone" with [`Self::own_commit_post_dv`] / [`Self::writer_saw_foreign_commit`], never by
    /// comparing the versions: `data_version` counts *detected changes*, so two commits (ours
    /// and another process's) can read as one.
    pub(crate) fn restamp_catalog_own_commit(&self, pre_dv: i64, post_dv: i64) {
        if let Ok(guard) = self.catalog.read()
            && let Some((dv, _)) = guard.as_ref()
        {
            let _ = dv.compare_exchange(pre_dv, post_dv, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    /// Whether another connection committed since `writer_dv_at_start`, the writer connection's
    /// own `PRAGMA data_version` read inside its write transaction. SQLite reports a connection
    /// only the commits of *other* connections, never its own, so a changed value after our
    /// commit means someone else's commit is in the database too — however many of them there
    /// were, and whether or not they merged into a single version step on another connection.
    pub(crate) fn writer_saw_foreign_commit(db: &PhoenixDb, writer_dv_at_start: i64) -> bool {
        Self::data_version_of(db.conn()) != writer_dv_at_start
    }

    /// Rebuilds the default smart-view snapshots a mutation invalidated, so the next click on
    /// any smart view is still O(1). Runs off the UI thread (inline in tests); the snapshots
    /// are built under a read lock in parallel and their id lookups after it is released.
    fn rewarm_smart_views(&self) {
        let catalog = Arc::clone(&self.catalog);
        let job = move || {
            let warmed = catalog
                .read()
                .ok()
                .and_then(|guard| guard.as_ref().map(|(_, cat)| cat.prewarm_smart_views()))
                .unwrap_or_default();
            build_lookups(&warmed);
        };
        #[cfg(test)]
        job();
        #[cfg(not(test))]
        {
            // Coalesce bursts of edits into one job.
            if self.smart_view_rewarm_pending.swap(true, Ordering::AcqRel) {
                return;
            }
            let pending = Arc::clone(&self.smart_view_rewarm_pending);
            // A plain thread, never a rayon worker: the job holds the catalog read lock while
            // its parallel build runs, and a pool worker could pick up a second job that queues
            // on that lock behind a UI-thread writer.
            let spawned = std::thread::Builder::new()
                .name("suzaku-smart-view-rewarm".into())
                .spawn(move || {
                    // Let a burst of edits land first so they share one rebuild.
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    pending.store(false, Ordering::Release);
                    job();
                });
            if spawned.is_err() {
                self.smart_view_rewarm_pending
                    .store(false, Ordering::Release);
            }
        }
    }

    /// Runs FTS5 (when `search.chars().count() >= 3`) or `LIKE` fallback (for `< 3`-char queries)
    /// across the checked metadata/comment/OCR indexes to obtain matching item IDs of any length.
    fn query_fts_item_ids(
        &self,
        search: &str,
        scope: &crate::filters::SearchScope,
        cancel: Option<&QueryCancel>,
    ) -> phoenix_core::Result<Vec<u32>> {
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        let short = search.chars().count() < 3;
        self.run_interruptible(|conn| {
            if superseded() {
                return Err(storage_error("query superseded".to_string()));
            }
            let mut unions: Vec<String> = Vec::new();
            let mut binds: Vec<String> = Vec::new();

            if !short {
                if scope.uses_items_fts() {
                    binds.push(scope.fts_expr(search));
                    unions.push(format!(
                        "SELECT rowid FROM items_fts WHERE items_fts MATCH ?{}",
                        binds.len()
                    ));
                }
                if scope.notes || scope.ocr_text {
                    binds.push(phoenix_db::search::fts_phrase(search));
                    let idx = binds.len();
                    if scope.notes {
                        unions.push(phoenix_db::comments::search_subquery(idx, false));
                    }
                    if scope.ocr_text {
                        unions.push(phoenix_db::ocr::search_subquery(idx, false));
                    }
                }
            } else if scope.ocr_text {
                // Short names and tags are matched in memory by FastCatalog. The trigram
                // indexes for notes and URLs cannot match fewer than three characters.
                binds.push(phoenix_db::search::like_pattern(search));
                unions.push(phoenix_db::ocr::search_subquery(1, true));
            }

            if unions.is_empty() {
                return Ok(Vec::new());
            }
            let sql = unions.join(" UNION ");
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| storage_error(format!("prepare fts: {e}")))?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(binds.iter().map(String::as_str)),
                    |r| r.get::<_, u32>(0),
                )
                .map_err(|e| storage_error(format!("query fts: {e}")))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_error(format!("read fts: {e}")))
        })
    }

    /// Whether `query` has a URL / note keyword whose SQLite hits were not resolved. The fast
    /// catalog holds no URL or note text, so with unresolved hits it would answer "nothing
    /// matches" (and that empty answer would be cached). This happens when the catalog turned
    /// fresh between [`Self::resolve_extra_hits`] (cold: skipped) and the catalog call: the
    /// query must then take the SQL path instead.
    pub(crate) fn unresolved_text_hits(query: &LiveQuery) -> bool {
        let extra = &query.extra;
        (!extra.url_text.is_empty() && extra.hits.url.is_none())
            || (!extra.note_text.is_empty() && extra.hits.note.is_none())
            || (crate::filters::effective_exif_filter(extra, &query.search).is_active()
                && extra.hits.exif.is_none())
    }

    /// Resolves the URL / note keyword and EXIF camera/GPS filters of `query` to item ids for the
    /// warm [`FastCatalog`] and returns a copy of the query carrying them. `None` when the query
    /// has no such predicate or when the catalog is not in use (on the cold SQL path, URL/note
    /// and SQLite-indexed `item_exif` predicates are evaluated directly in SQL).
    fn resolve_extra_hits(
        &self,
        query: &LiveQuery,
        fts_ids: Option<&[u32]>,
        can_use_catalog: bool,
        cancel: Option<&QueryCancel>,
    ) -> phoenix_core::Result<Option<LiveQuery>> {
        let extra = &query.extra;
        let has_text = !extra.url_text.is_empty() || !extra.note_text.is_empty();
        let has_exif = crate::filters::effective_exif_filter(extra, &query.search).is_active()
            && extra.hits.exif.is_none();
        let catalog_warm = can_use_catalog && self.with_fresh_catalog(|_| ()).is_some();
        let resolve_text =
            catalog_warm && has_text && (extra.hits.url.is_none() || extra.hits.note.is_none());
        let resolve_exif = catalog_warm && has_exif;
        if !resolve_text && !resolve_exif {
            return Ok(None);
        }
        let mut next = query.clone();
        if resolve_text {
            if !extra.url_text.is_empty() && next.extra.hits.url.is_none() {
                next.extra.hits.url = Some(Arc::new(self.column_text_hits(
                    "url",
                    &extra.url_text,
                    cancel,
                )?));
            }
            if !extra.note_text.is_empty() && next.extra.hits.note.is_none() {
                // The note keyword matches the item's note or any of its comments.
                let mut hits = self.column_text_hits("annotation", &extra.note_text, cancel)?;
                let text = extra.note_text.clone();
                hits.extend(self.run_interruptible(|conn| {
                    phoenix_db::comments::search_item_ids(conn, &text)
                        .map_err(|e| storage_error(format!("comment text hits: {e}")))
                })?);
                hits.sort_unstable();
                hits.dedup();
                next.extra.hits.note = Some(Arc::new(hits));
            }
        }
        if resolve_exif
            && let Some(hits) = self.resolve_exif_hits_for_catalog(&next, fts_ids, cancel)?
        {
            next.extra.hits.exif = Some(hits);
        }
        Ok(Some(next))
    }

    /// Ids whose `column` (`url` or `annotation`) contains `text`: the trigram index for three
    /// or more characters, a `LIKE` scan for shorter text.
    fn column_text_hits(
        &self,
        column: &'static str,
        text: &str,
        cancel: Option<&QueryCancel>,
    ) -> phoenix_core::Result<Vec<u32>> {
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        let (sql, bind) = if text.chars().count() >= 3 {
            (
                "SELECT rowid FROM items_fts WHERE items_fts MATCH ?1".to_string(),
                format!("{{{column}}} : {}", phoenix_db::search::fts_phrase(text)),
            )
        } else {
            (
                format!("SELECT id FROM items WHERE {column} LIKE ?1 ESCAPE '\\'"),
                phoenix_db::search::like_pattern(text),
            )
        };
        self.run_interruptible(|conn| {
            if superseded() {
                return Err(storage_error("query superseded".to_string()));
            }
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| storage_error(format!("prepare text hits: {e}")))?;
            let rows = stmt
                .query_map([bind], |r| r.get::<_, u32>(0))
                .map_err(|e| storage_error(format!("query text hits: {e}")))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_error(format!("read text hits: {e}")))
        })
    }

    /// The non-empty notes of `ids` as `(item id, annotation)`, for the tile captions.
    pub(crate) fn annotations_for(&self, ids: &[u32]) -> Vec<(u32, String)> {
        if ids.is_empty() {
            return Vec::new();
        }
        let marks = vec!["?"; ids.len()].join(", ");
        let sql = format!(
            "SELECT id, annotation FROM items WHERE annotation IS NOT NULL AND annotation != '' AND id IN ({marks})"
        );
        let guard = self.aux();
        let conn = guard.conn();
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| {
            Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?))
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    /// The stored palette swatches of `ids` as `(item id, r, g, b, share)`, read in chunks off
    /// the UI thread (image search ranks candidates by colour distance).
    pub(crate) fn item_palette_rows(&self, ids: &[u32]) -> Vec<(u32, u8, u8, u8, f32)> {
        let mut out = Vec::with_capacity(ids.len() * 4);
        for chunk in ids.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT item_id, r, g, b, ratio FROM item_palettes WHERE item_id IN ({marks})"
            );
            let guard = self.aux();
            let conn = guard.conn();
            let rows: phoenix_core::Result<Vec<_>> = (|| {
                let mut stmt = conn
                    .prepare(&sql)
                    .map_err(|e| storage_error(format!("prepare palettes: {e}")))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                        let ratio: f64 = r.get(4)?;
                        Ok((
                            r.get::<_, u32>(0)?,
                            r.get::<_, i64>(1)?.clamp(0, 255) as u8,
                            r.get::<_, i64>(2)?.clamp(0, 255) as u8,
                            r.get::<_, i64>(3)?.clamp(0, 255) as u8,
                            if ratio > 1.0 {
                                (ratio / 100.0) as f32
                            } else {
                                ratio as f32
                            },
                        ))
                    })
                    .map_err(|e| storage_error(format!("query palettes: {e}")))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| storage_error(format!("read palettes: {e}")))
            })();
            if let Ok(rows) = rows {
                out.extend(rows);
            }
        }
        out
    }

    /// Prefetches thumbnail resolution inputs for `ids` in one batched `aux` query (skipping
    /// items already in `resolved_thumbs` or `path_hints`), so image-search stage 3 can decode
    /// thumbnails in parallel with zero SQLite access.
    pub(crate) fn item_thumb_hints(&self, ids: &[u32]) -> HashMap<u32, ThumbHint> {
        let mut out = HashMap::with_capacity(ids.len());
        let mut remaining = Vec::new();
        {
            let resolved = self
                .resolved_thumbs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for &id in ids {
                if let Some(path) = resolved.get(&ItemId(id)) {
                    out.insert(id, ThumbHint::Cached(path.clone()));
                } else {
                    remaining.push(id);
                }
            }
        }
        if remaining.is_empty() {
            return out;
        }
        let mut missing = Vec::new();
        {
            let hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
            for id in remaining {
                if let Some((eagle_id, name, ext)) = hints.get(&ItemId(id)) {
                    out.insert(
                        id,
                        ThumbHint::Disk {
                            eagle_id: eagle_id.clone(),
                            name: name.clone(),
                            ext: ext.clone(),
                        },
                    );
                } else {
                    missing.push(id);
                }
            }
        }
        if !missing.is_empty() {
            let mut fetched = Vec::with_capacity(missing.len());
            for chunk in missing.chunks(500) {
                let marks = vec!["?"; chunk.len()].join(", ");
                let sql =
                    format!("SELECT id, eagle_id, name, ext FROM items WHERE id IN ({marks})");
                let guard = self.aux();
                let conn = guard.conn();
                if let Ok(mut stmt) = conn.prepare(&sql)
                    && let Ok(rows) =
                        stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                            Ok((
                                r.get::<_, u32>(0)?,
                                (
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, String>(3)?,
                                ),
                            ))
                        })
                {
                    for row in rows.flatten() {
                        fetched.push(row);
                    }
                }
            }
            if !fetched.is_empty() {
                let mut hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
                for (id, (eagle_id, name, ext)) in fetched {
                    hints.insert(ItemId(id), (eagle_id.clone(), name.clone(), ext.clone()));
                    out.insert(
                        id,
                        ThumbHint::Disk {
                            eagle_id,
                            name,
                            ext,
                        },
                    );
                }
            }
        }
        out
    }

    /// Resolves a thumbnail from a pre-fetched [`ThumbHint`] without touching SQLite or mutexes.
    pub(crate) fn resolve_thumb_from_hint(&self, hint: &ThumbHint) -> Option<PathBuf> {
        match hint {
            ThumbHint::Cached(path) => Some(path.clone()),
            ThumbHint::Disk {
                eagle_id,
                name,
                ext,
            } => self.resolve_thumb_on_disk(eagle_id, name, ext),
        }
    }

    /// Interrupts the first-page, snapshot or chunk query that is executing right now, if any. The
    /// interrupted call returns an error immediately instead of burning CPU until its result
    /// would be thrown away. The handle belongs to the read-only `query_conn`, so it can never
    /// cancel a write or a detail read; the running flag it checks under the same gate only
    /// keeps it from landing on the next query that starts right after.
    pub fn interrupt_running_query(&self) {
        {
            let running = self.query_running.lock().unwrap_or_else(|e| e.into_inner());
            if *running {
                self.interrupt.interrupt();
            }
        }
        let _g = self
            .catalog_build_signal
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.catalog_build_signal.1.notify_all();
    }

    /// Holds the writer mutex while `hold` runs, like a long edit from another thread would.
    #[cfg(test)]
    pub(crate) fn with_db_locked_for_test(&self, hold: impl FnOnce()) {
        let _db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        hold();
    }

    /// Holds the stage-query connection while `hold` runs, like a 1.5 M-row snapshot scan would.
    #[cfg(test)]
    pub(crate) fn with_query_conn_locked_for_test(&self, hold: impl FnOnce()) {
        let _conn = self.query_conn.lock().unwrap_or_else(|e| e.into_inner());
        hold();
    }

    /// The database file (tests that open a second connection, like the daemon's).
    #[cfg(test)]
    pub(crate) fn db_path_for_test(&self) -> &Path {
        &self.db_path
    }

    /// Runs raw SQL on the writer connection (tests that stage a database state).
    #[cfg(test)]
    pub(crate) fn exec_sql_for_test(&self, sql: &str) {
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        db.conn().execute_batch(sql).expect("test sql");
    }

    /// Text batches commit this many rows per transaction (tests: a small batch spans chunks).
    #[cfg(test)]
    pub(crate) fn set_text_chunk_rows_for_test(&self, rows: usize) {
        self.text_chunk_rows
            .store(rows, std::sync::atomic::Ordering::Relaxed);
    }

    /// How long a write waits for another process's write lock (tests: fail at once).
    #[cfg(test)]
    pub(crate) fn set_writer_patience_ms_for_test(&self, ms: u64) {
        self.writer_patience_ms.store(ms, Ordering::Relaxed);
    }

    /// Runs `hook(chunk)` after every committed chunk of a text batch, with no lock held.
    #[cfg(test)]
    pub(crate) fn set_text_chunk_hook_for_test(&self, hook: impl FnMut(usize) + Send + 'static) {
        *self
            .text_chunk_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
    }

    /// Drops the settings table so a write to it fails (tests of the failed-save paths).
    #[cfg(test)]
    pub(crate) fn drop_schema_meta_for_test(&self) {
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        db.conn()
            .execute_batch("DROP TABLE schema_meta")
            .expect("drop schema_meta");
    }

    /// Adds an AI-suggested (unconfirmed) assignment of `tag` to `item`.
    #[cfg(test)]
    pub(crate) fn insert_suggested_tag_for_test(&self, item: ItemId, tag: TagId) {
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        db.conn()
            .execute(
                "INSERT OR REPLACE INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 VALUES (?1, ?2, 1, 'ai', 1)",
                params![item.0, tag.0],
            )
            .expect("suggested row");
    }

    /// The read-only connection of the small lookups.
    pub(crate) fn aux(&self) -> ReadGuard<'_> {
        ReadGuard(self.aux_conn.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Runs `work` on the read-only stage-query connection as an interruptible query.
    fn run_interruptible<T>(&self, work: impl FnOnce(&rusqlite::Connection) -> T) -> T {
        let conn = self.query_conn.lock().unwrap_or_else(|e| e.into_inner());
        *self.query_running.lock().unwrap_or_else(|e| e.into_inner()) = true;
        let _running = RunningQuery(&self.query_running);
        work(&conn)
    }

    /// Loads folders, counts, and tag catalog from the database. Designed to handle 54k+ folders
    /// and 1.5M+ items cleanly using covering-index aggregate SQL queries (zero `items` table
    /// B-tree lookups). Only the first load uses it; later reloads of the tree use
    /// [`Self::load_folder_tree`] and keep the counts they already have.
    pub fn bootstrap(&self) -> phoenix_core::Result<LoadedLibraryBootstrap> {
        let (tree, totals) = {
            let db = self.aux();
            let conn = db.conn();
            // Hold a single DEFERRED read transaction across all four bootstrap queries so
            // folder metadata, direct folder counts, trashed folder counts, and library totals
            // observe one consistent WAL MVCC snapshot (rolled back cleanly on drop).
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
            // Direct item counts per folder: scan `idx_item_folders_folder` (covering) and
            // subtract only the trashed items via `idx_items_trashed` (covering), avoiding
            // 1.5M random primary-key table lookups into `items`.
            let mut counts: HashMap<u32, u32> = HashMap::new();
            {
                let mut stmt = tx
                    .prepare(BOOTSTRAP_FOLDER_COUNTS_SQL)
                    .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?)))
                    .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
                for row in rows.flatten() {
                    counts.insert(row.0, row.1);
                }
            }
            {
                let mut stmt = tx
                    .prepare(BOOTSTRAP_TRASHED_FOLDER_COUNTS_SQL)
                    .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?)))
                    .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
                for (folder_id, trashed) in rows.flatten() {
                    if let Some(entry) = counts.get_mut(&folder_id) {
                        *entry = entry.saturating_sub(trashed);
                        if *entry == 0 {
                            counts.remove(&folder_id);
                        }
                    }
                }
            }
            let tree = self.load_folder_tree_on(&tx, &counts)?;
            let locked = all_protected_folder_ids(&tree.folders);
            let totals = manage::count_all_excluding(&tx, &locked);
            (tree, totals)
        };
        let recent_count = totals.total_items.min(5_000);

        // Never force a folder: the app starts on All Items.
        let initial_folder: Option<FolderId> = None;
        let undo_journal = crate::undo_journal::load(self.aux().conn());
        // Parse `<data_dir>/boards.json` off the UI thread so installing a library with a
        // multi-megabyte moodboard store never stalls the UI frame.
        let boards = phoenix_core::board::load_boards(self.data_dir()).map_err(|e| e.to_string());

        Ok(LoadedLibraryBootstrap {
            folders: tree.folders,
            folder_meta: tree.folder_meta,
            tag_catalog: tree.tag_catalog,
            tag_groups: tree.tag_groups,
            tag_group_members: tree.tag_group_members,
            tag_parents: tree.tag_parents,
            total_items: totals.total_items,
            recent_count,
            unsorted_count: totals.unsorted,
            untagged_count: totals.untagged,
            favourites_count: totals.favourites,
            trash_count: totals.trash,
            initial_folder,
            undo_journal,
            boards,
        })
    }

    /// Reads the folder tree and the tag catalog (no item counts from the database): per-folder
    /// direct counts come from `direct_counts`, recursive counts are folded up the tree from
    /// them. After a structural edit (move, delete, reparent) the caller passes the direct
    /// counts it already has, so a 1.5 M-item library is never re-counted on the UI thread.
    pub fn load_folder_tree(
        &self,
        direct_counts: &HashMap<u32, u32>,
    ) -> phoenix_core::Result<FolderTree> {
        let db = self.aux();
        self.load_folder_tree_on(db.conn(), direct_counts)
    }

    /// [`Self::load_folder_tree`] on a private read-only connection, for worker threads: the
    /// shared aux connection stays free for the UI while 54k folders are read.
    pub fn load_folder_tree_off_thread(
        &self,
        direct_counts: &HashMap<u32, u32>,
    ) -> phoenix_core::Result<FolderTree> {
        let conn = open_read_only(&self.db_path)
            .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
        self.load_folder_tree_on(&conn, direct_counts)
    }

    /// The tag catalog and tag groups, on a private read-only connection: a new
    /// tag or tag group edit does not need the folder tree to be read again.
    pub fn load_tag_catalog_off_thread(&self) -> phoenix_core::Result<TagCatalogBundle> {
        let conn = open_read_only(&self.db_path)
            .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
        Ok(read_tag_catalog_and_groups(&conn))
    }

    fn load_folder_tree_on(
        &self,
        conn: &rusqlite::Connection,
        direct_counts: &HashMap<u32, u32>,
    ) -> phoenix_core::Result<FolderTree> {
        let counts = direct_counts;

        // Load all folders.
        let mut folders = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT id, eagle_id, parent_id, name, description, modified_at_ms, sort_order, pinned, eagle_extra_json
                     FROM folders
                     ORDER BY sort_order ASC, name COLLATE NOCASE ASC",
                )
                .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    let id = row.get::<_, u32>(0)?;
                    let eagle_id: Option<String> = row.get(1)?;
                    let parent_id: Option<u32> = row.get(2)?;
                    let name: String = row.get(3)?;
                    let description: Option<String> = row.get(4)?;
                    let modified_at_ms: i64 = row.get(5)?;
                    let sort_order: i32 = row.get(6)?;
                    let pinned: i64 = row.get(7)?;
                    let eagle_extra_json: Option<String> = row.get(8)?;
                    Ok(Folder {
                        id: FolderId(id),
                        eagle_id: eagle_id.map(EagleId),
                        parent_id: parent_id.map(FolderId),
                        name,
                        description,
                        tags: Vec::new(),
                        modified_at_ms,
                        sort_order,
                        cover_item_id: None,
                        pinned: pinned != 0,
                        item_count: counts.get(&id).copied().unwrap_or(0),
                        unseen_count: 0,
                        eagle_extra_json,
                    })
                })
                .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
            for f in rows.flatten() {
                folders.push(f);
            }
        }

        // Generic, arbitrary-depth folder statistics (no recursion, O(N)): every folder at any
        // depth is just a folder that may hold direct items, child folders, or both.
        let stats = compute_folder_stats(&folders, counts);
        let mut folder_meta = HashMap::with_capacity(folders.len());
        let cached_covers = self
            .resolved_folder_covers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut fnames = self.folder_names.lock().unwrap_or_else(|e| e.into_inner());
        fnames.clear();
        for (idx, f) in folders.iter_mut().enumerate() {
            let direct = stats.direct[idx];
            let recursive = stats.recursive[idx];
            let children = stats.child_count[idx];
            f.item_count = recursive;
            folder_meta.insert(
                f.id,
                FolderDisplayMeta {
                    cover_path: cached_covers.get(&f.id).map(|(_, path)| path.clone()),
                    is_creator: false,
                    set_count: children,
                    child_count: children,
                    direct_item_count: direct,
                    recursive_item_count: recursive,
                    has_direct_items: direct > 0,
                    has_children: children > 0,
                    ..FolderDisplayMeta::default()
                },
            );
            fnames.insert(f.id, (f.name.clone(), f.parent_id, recursive));
        }
        drop(fnames);

        let (tag_catalog, tag_groups, tag_group_members, tag_parents) =
            read_tag_catalog_and_groups(conn);
        Ok(FolderTree {
            folders,
            folder_meta,
            tag_catalog,
            tag_groups,
            tag_group_members,
            tag_parents,
        })
    }

    /// Items filed directly in `folder` (not trashed): one indexed count.
    pub fn folder_direct_count(&self, folder: FolderId) -> u32 {
        self.aux()
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM item_folders ifo JOIN items i ON i.id = ifo.item_id
                 WHERE ifo.folder_id = ?1 AND i.trashed_at_ms IS NULL",
                [folder.0],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    /// Resolves a cover thumbnail for a folder at any depth: the pinned cover item, else its first
    /// direct item, else the first item of its nearest descendant folder (bounded breadth-first
    /// walk, so a parent folder with only subfolders is never blank).
    pub fn folder_cover_path(&self, folder_id: FolderId) -> Option<PathBuf> {
        let rows = {
            let db = self.aux();
            find_cover_rows(db.conn(), folder_id)
        };
        rows.into_iter()
            .find_map(|(_, eagle_id, name, ext)| self.resolve_thumb_on_disk(&eagle_id, &name, &ext))
    }

    /// Direct child folders of `parent_id` (`None` = top-level folders), in manual sort order.
    pub fn direct_subfolders(&self, parent_id: Option<FolderId>) -> Vec<FolderId> {
        let db = self.aux();
        direct_subfolder_ids(db.conn(), parent_id)
    }

    /// Builds the SQL pieces of `query`, shared by the first-paint page ([`Self::query_first_page`])
    /// and the full id snapshot ([`Self::query_snapshot`]). Chunk hydration
    /// ([`Self::hydrate_ids`]) does not use it: it loads rows by primary key.
    fn build_query(query: &LiveQuery) -> BuiltQuery {
        Self::build_query_inner(query, true)
    }

    /// Same as [`Self::build_query`], omitting EXIF/GPS predicates so pre-EXIF candidate narrowing
    /// can discover unindexed/unprobed rows before the main query runs.
    fn build_query_without_exif(query: &LiveQuery) -> BuiltQuery {
        Self::build_query_inner(query, false)
    }

    fn build_query_inner(query: &LiveQuery, include_exif: bool) -> BuiltQuery {
        let LiveQuery {
            folder: active_folder,
            search: search_query,
            filter,
            include_subfolders,
            orientation,
            color,
            untagged_only,
            unsorted_only,
            trash_view,
            sort_key: _,
            sort_dir: _,
            extra,
        } = query;
        let (active_folder, include_subfolders, orientation, color) =
            (*active_folder, *include_subfolders, *orientation, *color);
        let (untagged_only, unsorted_only, trash_view) =
            (*untagged_only, *unsorted_only, *trash_view);
        // A `sort:` operator in the search box overrides the toolbar sort (except manual order,
        // which only the toolbar can pick).
        let (sort_key, sort_dir) = crate::fast_catalog::effective_sort(query);

        let mut joins = Vec::<String>::new();
        let mut wheres = Vec::<String>::new();
        let mut bind_vals = Vec::<rusqlite::types::Value>::new();

        if trash_view {
            wheres.push("i.trashed_at_ms IS NOT NULL".to_string());
        } else {
            wheres.push("i.trashed_at_ms IS NULL".to_string());
        }

        // `WITH RECURSIVE` prefix, only present when walking a folder subtree.
        let mut cte_sql = String::new();
        let mut direct_folder_join = false;
        if let Some(folder_id) = active_folder {
            let idx = bind_vals.len() + 1;
            bind_vals.push(rusqlite::types::Value::Integer(i64::from(folder_id.0)));
            if include_subfolders {
                // `UNION` (set semantics) keeps the walk cycle-safe; `IN (...)` keeps an item that
                // lives in two sibling subfolders to a single row and lets SQLite drive the lookup
                // from the `idx_item_folders_folder` index instead of scanning every item.
                cte_sql = format!(
                    "WITH RECURSIVE sub(id) AS (
                         SELECT id FROM folders WHERE id = ?{idx}
                         UNION
                         SELECT f.id FROM folders f JOIN sub s ON f.parent_id = s.id
                     ) "
                );
                wheres.push(
                    "i.id IN (SELECT ifo.item_id FROM item_folders ifo \
                     WHERE ifo.folder_id IN (SELECT id FROM sub))"
                        .to_string(),
                );
            } else {
                direct_folder_join = true;
                joins.push("JOIN item_folders ifo ON ifo.item_id = i.id".to_string());
                wheres.push(format!("ifo.folder_id = ?{idx}"));
            }
        }
        if unsorted_only {
            wheres.push(
                "NOT EXISTS (SELECT 1 FROM item_folders uf WHERE uf.item_id = i.id)".to_string(),
            );
        }
        if untagged_only {
            wheres.push("i.tags_text = ''".to_string());
        }
        if filter.favourite_only {
            wheres.push("i.favourite != 0".to_string());
        }
        if filter.unseen_only {
            wheres.push("i.seen = 0".to_string());
        }
        if let Some(min_r) = filter.min_rating {
            wheres.push(format!("i.rating >= ?{}", bind_vals.len() + 1));
            bind_vals.push(rusqlite::types::Value::Integer(i64::from(min_r)));
        }
        if !filter.kinds.is_empty() {
            let mut ks = Vec::new();
            for k in &filter.kinds {
                ks.push(format!("?{}", bind_vals.len() + 1));
                bind_vals.push(rusqlite::types::Value::Text(k.as_str().to_string()));
            }
            wheres.push(format!("i.kind IN ({})", ks.join(", ")));
        }
        if !filter.extensions.is_empty() {
            let mut exts = Vec::new();
            for ext in &filter.extensions {
                let norm = ext.trim().trim_start_matches('.').to_ascii_lowercase();
                exts.push(format!("?{}", bind_vals.len() + 1));
                bind_vals.push(rusqlite::types::Value::Text(norm.clone()));
                if norm == "jpg" {
                    exts.push(format!("?{}", bind_vals.len() + 1));
                    bind_vals.push(rusqlite::types::Value::Text("jpeg".to_string()));
                } else if norm == "jpeg" {
                    exts.push(format!("?{}", bind_vals.len() + 1));
                    bind_vals.push(rusqlite::types::Value::Text("jpg".to_string()));
                }
            }
            wheres.push(format!("i.ext IN ({})", exts.join(", ")));
        }
        for pred in &filter.tags {
            match pred {
                TagPredicate::Has(tag_id) => {
                    let idx = bind_vals.len() + 1;
                    wheres.push(format!(
                        "i.id IN (WITH RECURSIVE tag_sub(id) AS ( \
                             SELECT ?{idx} \
                             UNION SELECT t.id FROM tags t JOIN tag_sub s ON t.parent_id = s.id) \
                         SELECT it.item_id FROM item_tags it \
                         WHERE it.suggested = 0 AND it.tag_id IN (SELECT id FROM tag_sub))"
                    ));
                    bind_vals.push(rusqlite::types::Value::Integer(i64::from(tag_id.0)));
                }
                TagPredicate::Not(tag_id) => {
                    let idx = bind_vals.len() + 1;
                    wheres.push(format!(
                        "i.id NOT IN (WITH RECURSIVE tag_sub(id) AS ( \
                             SELECT ?{idx} \
                             UNION SELECT t.id FROM tags t JOIN tag_sub s ON t.parent_id = s.id) \
                         SELECT it.item_id FROM item_tags it \
                         WHERE it.suggested = 0 AND it.tag_id IN (SELECT id FROM tag_sub))"
                    ));
                    bind_vals.push(rusqlite::types::Value::Integer(i64::from(tag_id.0)));
                }
                TagPredicate::AnyOf(tag_ids) if !tag_ids.is_empty() => {
                    let mut ph = Vec::new();
                    for &tid in tag_ids {
                        ph.push(format!("?{}", bind_vals.len() + 1));
                        bind_vals.push(rusqlite::types::Value::Integer(i64::from(tid.0)));
                    }
                    wheres.push(format!(
                        "i.id IN (WITH RECURSIVE tag_sub(id) AS ( \
                             SELECT id FROM tags WHERE id IN ({}) \
                             UNION SELECT t.id FROM tags t JOIN tag_sub s ON t.parent_id = s.id) \
                         SELECT it.item_id FROM item_tags it \
                         WHERE it.suggested = 0 AND it.tag_id IN (SELECT id FROM tag_sub))",
                        ph.join(", ")
                    ));
                }
                TagPredicate::AllOf(tag_ids) => {
                    for &tid in tag_ids {
                        let idx = bind_vals.len() + 1;
                        wheres.push(format!(
                            "i.id IN (WITH RECURSIVE tag_sub(id) AS ( \
                                 SELECT ?{idx} \
                                 UNION SELECT t.id FROM tags t JOIN tag_sub s ON t.parent_id = s.id) \
                             SELECT it.item_id FROM item_tags it \
                             WHERE it.suggested = 0 AND it.tag_id IN (SELECT id FROM tag_sub))"
                        ));
                        bind_vals.push(rusqlite::types::Value::Integer(i64::from(tid.0)));
                    }
                }
                TagPredicate::HasExact(tag_id) => {
                    let idx = bind_vals.len() + 1;
                    wheres.push(format!(
                        "i.id IN (SELECT it.item_id FROM item_tags it \
                         WHERE it.suggested = 0 AND it.tag_id = ?{idx})"
                    ));
                    bind_vals.push(rusqlite::types::Value::Integer(i64::from(tag_id.0)));
                }
                TagPredicate::NotExact(tag_id) => {
                    let idx = bind_vals.len() + 1;
                    wheres.push(format!(
                        "NOT EXISTS (SELECT 1 FROM item_tags it \
                         WHERE it.item_id = i.id AND it.suggested = 0 AND it.tag_id = ?{idx})"
                    ));
                    bind_vals.push(rusqlite::types::Value::Integer(i64::from(tag_id.0)));
                }
                TagPredicate::Untagged => {
                    wheres.push("i.tags_text = ''".to_string());
                }
                TagPredicate::AnyOf(_) => {}
            }
        }
        if !filter.oklab_bins.is_empty() {
            let mut bs = Vec::new();
            for &bin in &filter.oklab_bins {
                bs.push(format!("?{}", bind_vals.len() + 1));
                bind_vals.push(rusqlite::types::Value::Integer(i64::from(bin)));
            }
            wheres.push(swatch_in_bins_sql(&bs.join(", ")));
        }
        if let Some(bucket) = color {
            // Same rule as the catalog's per-bucket bitmaps: classify the swatch's RGB, except a
            // placeholder swatch (black RGB, real stored bin) which goes by its stored bin.
            let bins = bins_for_color(bucket);
            let mut bs = Vec::new();
            for bin in bins {
                bs.push(format!("?{}", bind_vals.len() + 1));
                bind_vals.push(rusqlite::types::Value::Integer(i64::from(bin)));
            }
            let idx = bind_vals.len() + 1;
            bind_vals.push(rusqlite::types::Value::Integer(
                crate::fast_catalog::color_bucket_index(bucket) as i64,
            ));
            let in_bins = if bs.is_empty() {
                "0".to_string()
            } else {
                format!("COALESCE(cp.oklab_bin, 0) IN ({})", bs.join(", "))
            };
            wheres.push(swatch_in_bucket_sql(&in_bins, idx));
        }
        if let Some(orient) = orientation {
            match orient {
                OrientationFilter::Portrait => wheres.push("i.height > i.width".to_string()),
                OrientationFilter::Landscape => wheres.push("i.width > i.height".to_string()),
                OrientationFilter::Square => {
                    wheres.push("i.width > 0 AND i.width = i.height".to_string())
                }
            }
        }
        let dsl = crate::fast_catalog::parse_search(search_query);
        if let Some(dsl) = &dsl {
            Self::push_dsl_sql(dsl, &mut wheres, &mut bind_vals);
        }
        let q = dsl
            .as_ref()
            .and_then(|d| d.text.as_deref())
            .unwrap_or("")
            .trim();
        Self::push_extra_sql(
            extra,
            dsl.as_ref(),
            include_exif,
            &mut wheres,
            &mut bind_vals,
        );
        if !q.is_empty() && extra.semantic.is_none() {
            Self::push_text_sql(q, &extra.scope, &mut wheres, &mut bind_vals);
        }

        let join_sql = joins.join(" ");
        let where_sql = if wheres.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", wheres.join(" AND "))
        };

        let dir = match sort_dir {
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        };
        let order_sql = if let Some(similar) = extra.similar.as_ref().or(extra.semantic.as_ref()) {
            // Image-search results: best match first.
            let whens: String = similar
                .ids
                .iter()
                .enumerate()
                .map(|(rank, id)| format!("WHEN {id} THEN {rank}"))
                .collect::<Vec<_>>()
                .join(" ");
            if whens.is_empty() {
                "ORDER BY i.id".to_string()
            } else {
                format!("ORDER BY CASE i.id {whens} ELSE {} END", similar.ids.len())
            }
        } else {
            match sort_key {
                SortKey::Name => format!("ORDER BY i.name COLLATE NOCASE {dir}, i.id {dir}"),
                SortKey::CreatedAt => format!("ORDER BY i.created_at_ms {dir}, i.id {dir}"),
                SortKey::ModifiedAt => format!("ORDER BY i.modified_at_ms {dir}, i.id {dir}"),
                SortKey::SizeBytes => format!("ORDER BY i.size_bytes {dir}, i.id {dir}"),
                SortKey::Rating => {
                    format!("ORDER BY i.rating {dir}, i.created_at_ms DESC, i.id {dir}")
                }
                SortKey::Random(seed) => format!(
                    "ORDER BY ((i.id * 2654435761 + {}) % 2147483647) ASC, i.id ASC",
                    seed % 2_147_483_647
                ),
                SortKey::ManualFolderOrder => {
                    if direct_folder_join {
                        format!("ORDER BY ifo.position {dir}, i.id {dir}")
                    } else {
                        format!("ORDER BY i.created_at_ms {dir}, i.id {dir}")
                    }
                }
            }
        };

        BuiltQuery {
            cte_sql,
            join_sql,
            where_sql,
            order_sql,
            binds: bind_vals,
        }
    }

    /// SQL `WHERE` clauses for [`crate::filters::ExtraQuery`] (the warm-up fallback while
    /// [`FastCatalog`] loads). Mirrors `FastCatalog::apply_extra`.
    fn push_extra_sql(
        extra: &crate::filters::ExtraQuery,
        dsl: Option<&phoenix_core::ParsedQuery>,
        include_exif: bool,
        wheres: &mut Vec<String>,
        bind_vals: &mut Vec<rusqlite::types::Value>,
    ) {
        use rusqlite::types::Value;
        let bind = |v: Value, bind_vals: &mut Vec<Value>| {
            bind_vals.push(v);
            bind_vals.len()
        };
        let time = |col: &str,
                    t: &Option<crate::filters::TimeFilter>,
                    w: &mut Vec<String>,
                    b: &mut Vec<Value>| {
            if let Some(t) = t {
                if let Some(from) = t.from_ms {
                    let i = bind(Value::Integer(from), b);
                    w.push(format!("i.{col} >= ?{i}"));
                }
                if let Some(to) = t.to_ms {
                    let i = bind(Value::Integer(to), b);
                    w.push(format!("i.{col} < ?{i}"));
                }
            }
        };
        time("created_at_ms", &extra.added, wheres, bind_vals);
        time("modified_at_ms", &extra.modified, wheres, bind_vals);
        for (col, span_min, span_max) in [
            (
                "size_bytes",
                extra.size_bytes.min.map(|v| v as i64),
                extra.size_bytes.max.map(|v| v as i64),
            ),
            (
                "width",
                extra.width.min.map(i64::from),
                extra.width.max.map(i64::from),
            ),
            (
                "height",
                extra.height.min.map(i64::from),
                extra.height.max.map(i64::from),
            ),
        ] {
            if let Some(lo) = span_min {
                let i = bind(Value::Integer(lo), bind_vals);
                wheres.push(format!("i.{col} >= ?{i}"));
            }
            if let Some(hi) = span_max {
                let i = bind(Value::Integer(hi), bind_vals);
                wheres.push(format!("i.{col} <= ?{i}"));
            }
        }
        if !extra.duration_ms.is_unbounded() {
            wheres.push("i.duration_ms IS NOT NULL".to_string());
            if let Some(lo) = extra.duration_ms.min {
                let i = bind(Value::Integer(lo as i64), bind_vals);
                wheres.push(format!("i.duration_ms >= ?{i}"));
            }
            if let Some(hi) = extra.duration_ms.max {
                let i = bind(Value::Integer(hi as i64), bind_vals);
                wheres.push(format!("i.duration_ms <= ?{i}"));
            }
        }
        if let Some(ratio) = &extra.ratio {
            wheres.push("i.width > 0 AND i.height > 0".to_string());
            if let Some(lo) = ratio.min {
                let i = bind(Value::Real(f64::from(lo)), bind_vals);
                wheres.push(format!("(i.width * 1.0 / i.height) >= ?{i}"));
            }
            if let Some(hi) = ratio.max {
                let i = bind(Value::Real(f64::from(hi)), bind_vals);
                wheres.push(format!("(i.width * 1.0 / i.height) <= ?{i}"));
            }
        }
        if extra.rating_set != 0 {
            let levels: Vec<String> = (0..=5)
                .filter(|n| extra.rating_set & (1 << n) != 0)
                .map(|n| n.to_string())
                .collect();
            wheres.push(format!("i.rating IN ({})", levels.join(", ")));
        }
        if let Some(color) = &extra.custom_color {
            let bins: Vec<String> = color
                .bins()
                .iter()
                .map(|b| format!("?{}", bind(Value::Integer(i64::from(*b)), bind_vals)))
                .collect();
            wheres.push(swatch_in_bins_sql(&bins.join(", ")));
        }
        if !extra.folders.is_empty() {
            let ids: Vec<String> = extra
                .folders
                .iter()
                .map(|f| format!("?{}", bind(Value::Integer(i64::from(f.0)), bind_vals)))
                .collect();
            wheres.push(format!(
                "i.id IN (WITH RECURSIVE exf(id) AS ( \
                     SELECT id FROM folders WHERE id IN ({}) \
                     UNION SELECT f.id FROM folders f JOIN exf d ON f.parent_id = d.id) \
                 SELECT item_id FROM item_folders WHERE folder_id IN (SELECT id FROM exf))",
                ids.join(", ")
            ));
        }
        if !extra.excluded_folders.is_empty() {
            // `DesktopState::locked_folder_ids_set` already includes every locked folder and all of
            // its descendants, so no recursive `folders` CTE is needed here. Above 64 folders, pass
            // a single JSON array parameter to `json_each` so huge locked subtrees stay fast and
            // never approach SQLite's bind-variable cap.
            if extra.excluded_folders.len() <= 64 {
                let ids: Vec<String> = extra
                    .excluded_folders
                    .iter()
                    .map(|f| format!("?{}", bind(Value::Integer(i64::from(f.0)), bind_vals)))
                    .collect();
                wheres.push(format!(
                    "NOT EXISTS (SELECT 1 FROM item_folders lf \
                     WHERE lf.item_id = i.id AND lf.folder_id IN ({}))",
                    ids.join(", ")
                ));
            } else {
                let mut json_arr = String::with_capacity(extra.excluded_folders.len() * 6 + 2);
                json_arr.push('[');
                for (idx, f) in extra.excluded_folders.iter().enumerate() {
                    if idx > 0 {
                        json_arr.push(',');
                    }
                    use std::fmt::Write as _;
                    let _ = write!(json_arr, "{}", f.0);
                }
                json_arr.push(']');
                let param = bind(Value::Text(json_arr), bind_vals);
                wheres.push(format!(
                    "NOT EXISTS (SELECT 1 FROM item_folders lf \
                     WHERE lf.item_id = i.id \
                       AND lf.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?{param})))"
                ));
            }
        }
        if let Some(tids) = &extra.tag_group_tags {
            if tids.is_empty() {
                wheres.push("0 = 1".to_string());
            } else if tids.len() <= 64 {
                let ids: Vec<String> = tids
                    .iter()
                    .map(|t| format!("?{}", bind(Value::Integer(i64::from(t.0)), bind_vals)))
                    .collect();
                wheres.push(format!(
                    "i.id IN (SELECT it.item_id FROM item_tags it \
                     WHERE it.suggested = 0 AND it.tag_id IN ({}))",
                    ids.join(", ")
                ));
            } else {
                let mut json_arr = String::with_capacity(tids.len() * 6 + 2);
                json_arr.push('[');
                for (idx, t) in tids.iter().enumerate() {
                    if idx > 0 {
                        json_arr.push(',');
                    }
                    use std::fmt::Write as _;
                    let _ = write!(json_arr, "{}", t.0);
                }
                json_arr.push(']');
                let param = bind(Value::Text(json_arr), bind_vals);
                wheres.push(format!(
                    "i.id IN (SELECT it.item_id FROM item_tags it \
                     WHERE it.suggested = 0 \
                       AND it.tag_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?{param})))"
                ));
            }
        }
        for (col, has, text) in [
            ("url", extra.has_url, &extra.url_text),
            ("annotation", extra.has_note, &extra.note_text),
        ] {
            match has {
                Some(true) => wheres.push(format!("(i.{col} IS NOT NULL AND i.{col} != '')")),
                Some(false) => wheres.push(format!("(i.{col} IS NULL OR i.{col} = '')")),
                None => {}
            }
            if !text.is_empty() {
                let i = bind(
                    Value::Text(phoenix_db::search::like_pattern(text)),
                    bind_vals,
                );
                if col == "annotation" {
                    // The note keyword matches the item's note or any of its comments.
                    wheres.push(format!(
                        "(i.annotation LIKE ?{i} ESCAPE '\\' OR i.id IN ({}))",
                        phoenix_db::comments::search_subquery(i, true)
                    ));
                } else {
                    wheres.push(format!("i.{col} LIKE ?{i} ESCAPE '\\'"));
                }
            }
        }
        if include_exif {
            match crate::filters::effective_exif_from_parts(&extra.exif, dsl) {
                crate::filters::EffectiveExif::None => {}
                crate::filters::EffectiveExif::Contradictory => {
                    wheres.push("0".to_string());
                }
                crate::filters::EffectiveExif::Active(ref exif_filter) => {
                    let sql_filter = exif_backfill::exif_sql_filter(exif_filter);
                    let mut indexed = Vec::new();
                    sql_filter.push_item_subquery_sql("i", &mut indexed, bind_vals);
                    // Matches probed in memory, which Read-Only Mode could not store in `item_exif`.
                    match &extra.hits.exif {
                        Some(crate::filters::ExifHits::Include(ids)) => {
                            let list: Vec<String> = ids.iter().map(u32::to_string).collect();
                            let list = list.join(", ");
                            // Stale/unprobed rows were probed too: the fresh answer replaces theirs.
                            let fresh = "NOT EXISTS (SELECT 1 FROM item_exif st WHERE st.item_id = i.id \
                                         AND (st.catalog_size IS NOT i.size_bytes OR st.gps_probed = 0))";
                            wheres.extend(
                                indexed.into_iter().map(|sql| {
                                    format!("(({sql} AND {fresh}) OR i.id IN ({list}))")
                                }),
                            );
                        }
                        Some(crate::filters::ExifHits::Exclude(geotagged_ids)) => {
                            // Pure `-has:gps` in Read-Only Mode: exclude fresh SQLite geotagged
                            // rows AND any in-memory probed geotagged rows (ignoring stale rows
                            // that were re-probed in memory).
                            wheres.push(
                                "NOT EXISTS (SELECT 1 FROM item_exif ie WHERE ie.item_id = i.id \
                                 AND ie.gps_lat IS NOT NULL AND ie.gps_lon IS NOT NULL \
                                 AND ie.catalog_size IS i.size_bytes AND ie.gps_probed != 0)"
                                    .to_string(),
                            );
                            if !geotagged_ids.is_empty() {
                                let list: Vec<String> =
                                    geotagged_ids.iter().map(u32::to_string).collect();
                                wheres.push(format!("i.id NOT IN ({})", list.join(", ")));
                            }
                        }
                        None => wheres.append(&mut indexed),
                    }
                }
            }
        }
        if let Some(similar) = &extra.similar {
            let ids: Vec<String> = similar.ids.iter().map(u32::to_string).collect();
            if ids.is_empty() {
                wheres.push("0".to_string());
            } else {
                wheres.push(format!("i.id IN ({})", ids.join(", ")));
            }
        }
        if let Some(semantic) = &extra.semantic {
            let ids: Vec<String> = semantic.ids.iter().map(u32::to_string).collect();
            if ids.is_empty() {
                wheres.push("0".to_string());
            } else {
                wheres.push(format!("i.id IN ({})", ids.join(", ")));
            }
        }
    }

    /// SQL `WHERE` clause for the search box's free text restricted to `scope` (mirrors
    /// `FastCatalog::apply_text`). Three or more characters use the trigram index over the scope's
    /// columns, shorter text matches name and tags with `LIKE`; folder names, folder descriptions
    /// and extensions always use `LIKE`.
    fn push_text_sql(
        q: &str,
        scope: &crate::filters::SearchScope,
        wheres: &mut Vec<String>,
        bind_vals: &mut Vec<rusqlite::types::Value>,
    ) {
        use rusqlite::types::Value;
        let short = q.chars().count() < 3;
        let needs_like = (short && (scope.name || scope.tags || scope.ocr_text))
            || scope.folder_name
            || scope.folder_description;
        // Bound only when a `LIKE` part uses it (SQLite rejects unused parameters).
        let like_idx = if needs_like {
            bind_vals.push(Value::Text(phoenix_db::search::like_pattern(q)));
            bind_vals.len()
        } else {
            0
        };
        let mut parts: Vec<String> = Vec::new();
        if q.chars().count() >= 3 {
            if scope.uses_items_fts() {
                bind_vals.push(Value::Text(scope.fts_expr(q)));
                parts.push(format!(
                    "i.id IN (SELECT rowid FROM items_fts WHERE items_fts MATCH ?{})",
                    bind_vals.len()
                ));
            }
            if scope.notes || scope.ocr_text {
                bind_vals.push(Value::Text(phoenix_db::search::fts_phrase(q)));
                let phrase_idx = bind_vals.len();
                if scope.notes {
                    // Comments have their own trigram index; the Notes scope covers them.
                    parts.push(format!(
                        "i.id IN ({})",
                        phoenix_db::comments::search_subquery(phrase_idx, false)
                    ));
                }
                if scope.ocr_text {
                    parts.push(format!(
                        "i.id IN ({})",
                        phoenix_db::ocr::search_subquery(phrase_idx, false)
                    ));
                }
            }
        } else {
            if scope.name {
                parts.push(format!("i.name LIKE ?{like_idx} ESCAPE '\\'"));
            }
            if scope.tags {
                parts.push(format!("i.tags_text LIKE ?{like_idx} ESCAPE '\\'"));
            }
            if scope.ocr_text {
                parts.push(format!(
                    "i.id IN ({})",
                    phoenix_db::ocr::search_subquery(like_idx, true)
                ));
            }
        }
        if scope.folder_name {
            parts.push(format!(
                "i.id IN (SELECT ifo.item_id FROM item_folders ifo JOIN folders fo ON fo.id = ifo.folder_id \
                 WHERE fo.name LIKE ?{like_idx} ESCAPE '\\')"
            ));
        }
        if scope.folder_description {
            parts.push(format!(
                "i.id IN (SELECT ifo.item_id FROM item_folders ifo JOIN folders fo ON fo.id = ifo.folder_id \
                 WHERE fo.description LIKE ?{like_idx} ESCAPE '\\')"
            ));
        }
        // The extension scope reads `.jpg` as `jpg` (as the catalog does); a bare "." names no
        // extension and matches nothing.
        let ext_needle = q.trim_start_matches('.');
        if scope.extension && !ext_needle.is_empty() {
            bind_vals.push(Value::Text(phoenix_db::search::like_pattern(ext_needle)));
            parts.push(format!("i.ext LIKE ?{} ESCAPE '\\'", bind_vals.len()));
        }
        if parts.is_empty() {
            // A scope that cannot match this text (URL / notes only, under three characters).
            wheres.push("0".to_string());
        } else {
            wheres.push(format!("({})", parts.join(" OR ")));
        }
    }

    /// SQL `WHERE` clauses for the structured operators of a parsed search string (the warm-up
    /// fallback while [`FastCatalog`] loads). Mirrors `FastCatalog::apply_dsl`: tag and folder
    /// names match case-insensitively, an unknown `tag:` / `folder:` matches nothing.
    fn push_dsl_sql(
        dsl: &phoenix_core::ParsedQuery,
        wheres: &mut Vec<String>,
        bind_vals: &mut Vec<rusqlite::types::Value>,
    ) {
        use rusqlite::types::Value;
        fn bind(v: Value, bind_vals: &mut Vec<Value>) -> usize {
            bind_vals.push(v);
            bind_vals.len()
        }
        if dsl.panoramic {
            wheres.push(
                "i.width > 0 AND i.height > 0 AND CAST(i.width AS INTEGER) >= CAST(i.height AS INTEGER) * 2"
                    .to_string(),
            );
        } else if let Some(shape) = dsl.shape {
            use phoenix_core::query::Shape;
            let op = match shape {
                Shape::Portrait => "<",
                Shape::Landscape => ">",
                Shape::Square => "=",
            };
            wheres.push(format!(
                "i.width > 0 AND i.height > 0 AND i.width {op} i.height"
            ));
        }
        for (bound, op) in [(dsl.effective_after_ms(), ">="), (dsl.before_ms, "<")] {
            if let Some(ms) = bound {
                let idx = bind(Value::Integer(ms), bind_vals);
                wheres.push(format!("i.created_at_ms {op} ?{idx}"));
            }
        }
        for name in &dsl.include_tags {
            let idx = bind(Value::Text(name.clone()), bind_vals);
            wheres.push(format!(
                "i.id IN (WITH RECURSIVE dslt(id) AS ( \
                     SELECT id FROM tags WHERE name = ?{idx} COLLATE NOCASE \
                     UNION SELECT t.id FROM tags t JOIN dslt d ON t.parent_id = d.id) \
                 SELECT it.item_id FROM item_tags it \
                 WHERE it.suggested = 0 AND it.tag_id IN (SELECT id FROM dslt))"
            ));
        }
        for name in &dsl.exclude_tags {
            let idx = bind(Value::Text(name.clone()), bind_vals);
            // Non-correlated `NOT IN` materializes the recursive tag subtree and its item ids
            // once (item_tags.item_id is NOT NULL PK/FK) instead of re-running the recursive CTE
            // per candidate row.
            wheres.push(format!(
                "i.id NOT IN (WITH RECURSIVE dslt(id) AS ( \
                     SELECT id FROM tags WHERE name = ?{idx} COLLATE NOCASE \
                     UNION SELECT t.id FROM tags t JOIN dslt d ON t.parent_id = d.id) \
                 SELECT it.item_id FROM item_tags it \
                 WHERE it.suggested = 0 AND it.tag_id IN (SELECT id FROM dslt))"
            ));
        }
        for name in &dsl.exact_include_tags {
            let idx = bind(Value::Text(name.clone()), bind_vals);
            // `CROSS JOIN` anchors the subquery on `idx_tags_name_nocase` -> `idx_item_tags_tag`
            // so SQLite never scans `item_tags` or `tags` regardless of `sqlite_stat1`.
            wheres.push(format!(
                "i.id IN (SELECT it.item_id FROM tags t CROSS JOIN item_tags it ON it.tag_id = t.id \
                 WHERE it.suggested = 0 AND t.name = ?{idx} COLLATE NOCASE)"
            ));
        }
        for name in &dsl.exact_exclude_tags {
            let idx = bind(Value::Text(name.clone()), bind_vals);
            // Correlated `NOT EXISTS` anchored on `idx_tags_name_nocase` -> exact `(tag_id,
            // suggested, item_id)` / PK point seek avoids materializing large exclusion lists and
            // avoids scanning all tags of each candidate item.
            wheres.push(format!(
                "NOT EXISTS (SELECT 1 FROM tags t CROSS JOIN item_tags it ON it.tag_id = t.id \
                 WHERE it.item_id = i.id AND it.suggested = 0 AND t.name = ?{idx} COLLATE NOCASE)"
            ));
        }
        let extensions = dsl.extension_matches();
        if !extensions.is_empty() {
            let exts: Vec<String> = extensions
                .into_iter()
                .map(|ext| format!("?{}", bind(Value::Text(ext), bind_vals)))
                .collect();
            wheres.push(format!("lower(i.ext) IN ({})", exts.join(", ")));
        }
        if !dsl.kinds.is_empty() {
            let mut ks = Vec::new();
            for kind in &dsl.kinds {
                ks.push(format!(
                    "?{}",
                    bind(Value::Text(kind.as_str().to_string()), bind_vals)
                ));
            }
            wheres.push(format!("i.kind IN ({})", ks.join(", ")));
        }
        if let Some(min) = dsl.min_rating {
            let idx = bind(Value::Integer(i64::from(min)), bind_vals);
            wheres.push(format!("i.rating >= ?{idx}"));
        }
        if let Some(max) = dsl.max_rating {
            let idx = bind(Value::Integer(i64::from(max)), bind_vals);
            wheres.push(format!("i.rating <= ?{idx}"));
        }
        if dsl.favourite_only {
            wheres.push("i.favourite != 0".to_string());
        }
        if dsl.unseen_only {
            wheres.push("i.seen = 0".to_string());
        }
        if dsl.untagged_only {
            wheres.push(
                "NOT EXISTS (SELECT 1 FROM item_tags ut WHERE ut.item_id = i.id AND ut.suggested = 0)"
                    .to_string(),
            );
        }
        if dsl.unsorted_only {
            wheres.push(
                "NOT EXISTS (SELECT 1 FROM item_folders uf WHERE uf.item_id = i.id)".to_string(),
            );
        }
        if let Some(folder) = &dsl.folder {
            let idx = bind(Value::Text(folder.clone()), bind_vals);
            wheres.push(format!(
                "i.id IN (WITH RECURSIVE dslf(id) AS ( \
                     SELECT id FROM folders WHERE name = ?{idx} COLLATE NOCASE \
                     UNION SELECT f.id FROM folders f JOIN dslf d ON f.parent_id = d.id) \
                 SELECT item_id FROM item_folders WHERE folder_id IN (SELECT id FROM dslf))"
            ));
        }
    }

    /// The fast first-paint batch of `query`: the first `limit` matches, fully hydrated, so a
    /// folder or view shows content at once without waiting for the full id snapshot.
    ///
    /// Uses the in-memory [`FastCatalog`] (< 2 ms!) whenever warm, falling back to SQLite only
    /// during the initial ~1–2 s warmup on huge libraries.
    pub fn query_first_page(
        &self,
        query: &LiveQuery,
        limit: usize,
        cancel: Option<&QueryCancel>,
    ) -> phoenix_core::Result<LiveQueryPage> {
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        // Fast path: in-memory RoaringBitmap + Columnar catalog (verified fresh via data_version).
        // Handles ALL search lengths (including 1–2 char queries via in-RAM tag + name matching!)
        // so typing or clearing search NEVER falls back to a slow 1.5M-row SQLite `LIKE` scan.
        // Only the DSL's residual free text goes to FTS5; operators are evaluated structurally.
        let free_text = crate::fast_catalog::search_free_text(&query.search);
        let q = free_text.trim();
        let can_use_catalog = !crate::fast_catalog::needs_sql_manual_order(query);
        let fts_ids = if can_use_catalog
            && query.extra.semantic.is_none()
            && ((q.chars().count() >= 3 && query.extra.scope.uses_fts())
                || (!q.is_empty() && query.extra.scope.ocr_text))
            && self.with_fresh_catalog(|_| ()).is_some()
        {
            Some(self.query_fts_item_ids(q, &query.extra.scope, cancel)?)
        } else {
            None
        };
        let resolved =
            self.resolve_extra_hits(query, fts_ids.as_deref(), can_use_catalog, cancel)?;
        let query = resolved.as_ref().unwrap_or(query);
        if superseded() {
            return Err(storage_error("query superseded".to_string()));
        }
        let fast_ids = if can_use_catalog && !Self::unresolved_text_hits(query) {
            self.with_fresh_catalog(|cat| {
                cat.query_first_page_ids(query, fts_ids.as_deref(), limit)
            })
        } else {
            None
        };
        if let Some(ids) = fast_ids {
            let hydrated = self.hydrate_ids_cancellable(&ids, &superseded)?;
            let items = hydrated.items.into_iter().flatten().collect();
            return Ok(LiveQueryPage {
                items,
                media_paths: hydrated.media_paths,
            });
        }

        let probed = self.ensure_narrow_sql_exif_indexed(query, cancel)?;
        let query = probed.as_ref().unwrap_or(query);
        let built = Self::build_query(query);
        let limit_idx = built.binds.len() + 1;
        let mut binds = built.binds.clone();
        binds.push(rusqlite::types::Value::Integer(limit as i64));
        let data_sql = format!(
            "{}SELECT {ITEM_COLUMNS}
             FROM items i
             {}
             {}
             {}
             LIMIT ?{limit_idx}",
            built.cte_sql, built.join_sql, built.where_sql, built.order_sql
        );
        let rows = self.run_interruptible(|conn| {
            if superseded() {
                return Err(storage_error("query superseded".to_string()));
            }
            let mut stmt = conn
                .prepare(&data_sql)
                .map_err(|e| storage_error(format!("prepare page: {e}")))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(binds.iter()), read_item_row)
                .map_err(|e| storage_error(format!("query page: {e}")))?;
            // A row that fails mid-iteration (an interrupt lands here) fails the whole page
            // rather than silently returning a short one.
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_error(format!("read page: {e}")))
        })?;
        let (items, media_paths) = self.finish_rows(rows, &superseded)?;
        Ok(LiveQueryPage { items, media_paths })
    }

    /// Shared-`Arc` variant of [`Self::query_snapshot`]: unfiltered `AllItems` queries return the
    /// cached `Arc<QuerySnapshot>` directly from [`FastCatalog`] in < 0.01 ms with zero clones.
    pub fn query_snapshot_arc(
        &self,
        query: &LiveQuery,
        cancel: Option<&QueryCancel>,
    ) -> phoenix_core::Result<Arc<QuerySnapshot>> {
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        // Only the DSL's residual free text goes to FTS5; operators are evaluated structurally.
        let free_text = crate::fast_catalog::search_free_text(&query.search);
        let q = free_text.trim();
        let can_use_catalog = !crate::fast_catalog::needs_sql_manual_order(query);
        let fts_ids = if can_use_catalog
            && query.extra.semantic.is_none()
            && ((q.chars().count() >= 3 && query.extra.scope.uses_fts())
                || (!q.is_empty() && query.extra.scope.ocr_text))
            && self.with_fresh_catalog(|_| ()).is_some()
        {
            Some(self.query_fts_item_ids(q, &query.extra.scope, cancel)?)
        } else {
            None
        };
        let resolved =
            self.resolve_extra_hits(query, fts_ids.as_deref(), can_use_catalog, cancel)?;
        let query = resolved.as_ref().unwrap_or(query);
        if superseded() {
            return Err(storage_error("query superseded".to_string()));
        }
        if can_use_catalog
            && !Self::unresolved_text_hits(query)
            && let Some(snap) =
                self.with_fresh_catalog(|cat| cat.query_snapshot_arc(query, fts_ids.as_deref()))
        {
            return Ok(snap);
        }
        self.query_snapshot(query, cancel).map(Arc::new)
    }

    /// The full id snapshot of `query`: every matching id and its pixel dimensions in display
    /// order. Uses the in-memory [`FastCatalog`] (< 2–8 ms on 1.5M items!) whenever warm, falling
    /// back to SQLite only during initial warmup.
    pub fn query_snapshot(
        &self,
        query: &LiveQuery,
        cancel: Option<&QueryCancel>,
    ) -> phoenix_core::Result<QuerySnapshot> {
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        // Only the DSL's residual free text goes to FTS5; operators are evaluated structurally.
        let free_text = crate::fast_catalog::search_free_text(&query.search);
        let q = free_text.trim();
        let can_use_catalog = !crate::fast_catalog::needs_sql_manual_order(query);
        let fts_ids = if can_use_catalog
            && query.extra.semantic.is_none()
            && ((q.chars().count() >= 3 && query.extra.scope.uses_fts())
                || (!q.is_empty() && query.extra.scope.ocr_text))
            && self.with_fresh_catalog(|_| ()).is_some()
        {
            Some(self.query_fts_item_ids(q, &query.extra.scope, cancel)?)
        } else {
            None
        };
        let resolved =
            self.resolve_extra_hits(query, fts_ids.as_deref(), can_use_catalog, cancel)?;
        let query = resolved.as_ref().unwrap_or(query);
        if superseded() {
            return Err(storage_error("query superseded".to_string()));
        }
        if can_use_catalog
            && !Self::unresolved_text_hits(query)
            && let Some(snap) =
                self.with_fresh_catalog(|cat| cat.query_snapshot(query, fts_ids.as_deref()))
        {
            return Ok(snap);
        }

        let probed = self.ensure_narrow_sql_exif_indexed(query, cancel)?;
        let query = probed.as_ref().unwrap_or(query);
        #[cfg(test)]
        self.sql_snapshot_scans.fetch_add(1, Ordering::AcqRel);
        let built = Self::build_query(query);
        let sql = format!(
            "{}SELECT i.id, i.width, i.height FROM items i {} {} {}",
            built.cte_sql, built.join_sql, built.where_sql, built.order_sql
        );
        let (ids, dims) = self.run_interruptible(|conn| {
            if superseded() {
                return Err(storage_error("query superseded".to_string()));
            }
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| storage_error(format!("prepare snapshot: {e}")))?;
            let mut rows = stmt
                .query(rusqlite::params_from_iter(built.binds.iter()))
                .map_err(|e| storage_error(format!("query snapshot: {e}")))?;
            let mut ids = Vec::<u32>::new();
            let mut dims = Vec::<(u16, u16)>::new();
            while let Some(row) = rows
                .next()
                .map_err(|e| storage_error(format!("read snapshot: {e}")))?
            {
                let id: u32 = row.get(0).map_err(|e| storage_error(e.to_string()))?;
                let width: i64 = row.get(1).map_err(|e| storage_error(e.to_string()))?;
                let height: i64 = row.get(2).map_err(|e| storage_error(e.to_string()))?;
                ids.push(id);
                dims.push(scale_dims(
                    width.clamp(0, i64::from(u32::MAX)) as u32,
                    height.clamp(0, i64::from(u32::MAX)) as u32,
                ));
                if ids.len().is_multiple_of(8_192) && superseded() {
                    return Err(storage_error("query superseded".to_string()));
                }
            }
            Ok((ids, dims))
        })?;
        // The id lookup is built here, on the query worker, never on the UI thread.
        Ok(QuerySnapshot::new(ids, dims).with_lookup())
    }

    /// Loads the rows for `ids` (one chunk), in the order given. Rows that no longer exist come
    /// back as `None`. Uses the dedicated `hydrate_conn` so scrolling never waits behind a long
    /// `query_snapshot` scan on `query_conn`.
    pub fn hydrate_ids(&self, ids: &[u32]) -> phoenix_core::Result<Hydrated> {
        self.hydrate_ids_cancellable(ids, &|| false)
    }

    /// Cancellable variant of [`Self::hydrate_ids`]: immediately aborts disk path probes if the
    /// user jumps elsewhere in the list.
    pub fn hydrate_ids_cancellable(
        &self,
        ids: &[u32],
        superseded: &(dyn Fn() -> bool + Sync),
    ) -> phoenix_core::Result<Hydrated> {
        if ids.is_empty() {
            return Ok(Hydrated::default());
        }
        if superseded() {
            return Err(storage_error("query superseded".to_string()));
        }
        let placeholders = vec!["?"; ids.len()].join(", ");
        let sql = format!("SELECT {ITEM_COLUMNS} FROM items i WHERE i.id IN ({placeholders})");
        let rows = {
            let slot = self.hydrate_rr.fetch_add(1, Ordering::Relaxed) % self.hydrate_conns.len();
            let conn = self.hydrate_conns[slot]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| storage_error(format!("prepare hydrate: {e}")))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(ids.iter()), read_item_row)
                .map_err(|e| storage_error(format!("query hydrate: {e}")))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_error(format!("read hydrate: {e}")))?
        };
        let (summaries, media_paths) = self.finish_rows(rows, superseded)?;
        let mut by_id: HashMap<ItemId, ItemSummary> =
            summaries.into_iter().map(|s| (s.id, s)).collect();
        Ok(Hydrated {
            items: ids.iter().map(|&id| by_id.remove(&ItemId(id))).collect(),
            media_paths,
        })
    }

    /// Locates thumbnails on disk **in parallel** (using `rayon`, checking the 65k `resolved_thumbs`
    /// cache first) with NO locks held during filesystem I/O, then merges hints & resolved paths
    /// in one brief critical section.
    fn finish_rows(
        &self,
        rows: Vec<(ItemSummary, String, i64)>,
        superseded: &(dyn Fn() -> bool + Sync),
    ) -> phoenix_core::Result<HydratedRows> {
        if superseded() {
            return Err(storage_error("query superseded".to_string()));
        }
        // Fast pass: grab already-resolved thumbnail paths in one brief lock, evicting any item
        // whose `modified_at_ms` changed (e.g. a custom thumbnail set via `phoenixd`).
        let mut stale_paths: Vec<PathBuf> = Vec::new();
        let mut changed_ids: HashSet<ItemId> = HashSet::new();
        let cached: Vec<Option<PathBuf>> = {
            let mut thumbs = self
                .resolved_thumbs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut stamps = self
                .thumb_modified_stamps
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if stamps.len() + rows.len() > 65_536 {
                let drop_n = stamps.len() / 2;
                let keys: Vec<ItemId> = stamps.keys().take(drop_n).copied().collect();
                for k in keys {
                    stamps.remove(&k);
                }
            }
            rows.iter()
                .map(|(summary, _, modified_at_ms)| {
                    if let Some(&prev_mod) = stamps.get(&summary.id)
                        && prev_mod != *modified_at_ms
                    {
                        changed_ids.insert(summary.id);
                        stamps.insert(summary.id, *modified_at_ms);
                        if let Some(old) = thumbs.remove(&summary.id) {
                            stale_paths.push(old);
                        }
                        return None;
                    }
                    stamps.entry(summary.id).or_insert(*modified_at_ms);
                    thumbs.get(&summary.id).cloned()
                })
                .collect()
        };
        if !changed_ids.is_empty() {
            self.refresh_uploads_present();
            for old in &stale_paths {
                crate::assets::invalidate_cached_path(old);
            }
        }
        // Resolve ONLY cache misses in parallel across CPU cores, aborting quickly if superseded.
        let resolved: Vec<Option<PathBuf>> = rows
            .par_iter()
            .zip(cached.par_iter())
            .map(|((summary, eagle_id, _), hit)| {
                if hit.is_some() {
                    return hit.clone();
                }
                if superseded() {
                    return None;
                }
                self.resolve_thumb_on_disk(eagle_id, &summary.name, &summary.ext)
            })
            .collect();
        if superseded() {
            return Err(storage_error("query superseded".to_string()));
        }

        let mut items = Vec::with_capacity(rows.len());
        let mut media_paths = HashMap::with_capacity(rows.len());
        let mut new_hints = Vec::with_capacity(rows.len());
        let mut new_thumbs = Vec::new();
        let mut newly_discovered = Vec::new();
        for (((summary, eagle_id, _), path_opt), was_cached) in rows
            .into_iter()
            .zip(resolved)
            .zip(cached.iter().map(Option::is_some))
        {
            if let Some(p) = path_opt {
                if !was_cached {
                    newly_discovered.push((summary.id, p.clone()));
                }
                new_thumbs.push((summary.id, p.clone()));
                media_paths.insert(summary.id, (p, 0));
            }
            new_hints.push((
                summary.id,
                (eagle_id, summary.name.clone(), summary.ext.clone()),
            ));
            items.push(summary);
        }
        if !newly_discovered.is_empty()
            && let Some(ref idx_path) = self.thumb_index_path
        {
            crate::fast_tile_cache::append_thumb_paths(idx_path, &newly_discovered);
        }
        {
            let mut hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
            if hints.len() + new_hints.len() > 65_536 {
                // Keep half instead of wiping the entire cache.
                let drop_n = hints.len() / 2;
                let keys: Vec<ItemId> = hints.keys().take(drop_n).copied().collect();
                for k in keys {
                    hints.remove(&k);
                }
            }
            for (id, hint) in new_hints {
                hints.insert(id, hint);
            }
        }
        if !new_thumbs.is_empty() {
            let mut thumbs = self
                .resolved_thumbs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if thumbs.len() + new_thumbs.len() > 65_536 {
                let drop_n = thumbs.len() / 2;
                let keys: Vec<ItemId> = thumbs.keys().take(drop_n).copied().collect();
                for k in keys {
                    thumbs.remove(&k);
                }
            }
            for (id, p) in new_thumbs {
                thumbs.insert(id, p);
            }
        }
        if !changed_ids.is_empty() {
            for id in &changed_ids {
                if let Some((p, _)) = media_paths.get(id) {
                    crate::assets::invalidate_cached_path(p);
                }
            }
        }
        Ok((items, media_paths))
    }

    /// Returns the subset of `item_ids` that belong to at least one folder in `locked_folders`,
    /// delegating to the canonical batched `json_each` query in `phoenix-db`.
    pub fn locked_item_ids_among(
        &self,
        item_ids: &[ItemId],
        locked_folders: &HashSet<FolderId>,
    ) -> phoenix_core::Result<HashSet<ItemId>> {
        if item_ids.is_empty() || locked_folders.is_empty() {
            return Ok(HashSet::new());
        }
        let locked_vec: Vec<FolderId> = locked_folders.iter().copied().collect();
        let db = self.aux();
        phoenix_db::folders::locked_item_ids_among_in_conn(db.conn(), item_ids, &locked_vec)
    }

    /// Returns the authoritative folder IDs an item is currently filed in.
    pub fn item_folder_ids(&self, id: ItemId) -> phoenix_core::Result<Vec<FolderId>> {
        let db = self.aux();
        let mut stmt = db
            .conn()
            .prepare("SELECT folder_id FROM item_folders WHERE item_id = ?1 ORDER BY position")
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([id.0], |r| r.get::<_, u32>(0).map(FolderId))
            .map_err(storage_err)?;
        Ok(rows.flatten().collect())
    }

    /// Loads full item metadata (tags, palettes, folders, annotation, url) for the Inspector.
    pub fn get_item_detail(
        &self,
        id: ItemId,
    ) -> phoenix_core::Result<Option<(Item, InspectorExtraMeta)>> {
        self.get_item_detail_excluding(id, &[])
    }

    /// Loads full item metadata for the Inspector, refusing items that belong to any folder in
    /// `excluded_folders` and excluding items in `excluded_folders` from the "Similar" strip and
    /// its `+N more` count.
    pub fn get_item_detail_excluding(
        &self,
        id: ItemId,
        excluded_folders: &[FolderId],
    ) -> phoenix_core::Result<Option<(Item, InspectorExtraMeta)>> {
        let db = self.aux();
        let conn = db.conn();

        let item_opt = conn
            .query_row(
                "SELECT id, eagle_id, name, ext, kind, size_bytes, width, height, duration_ms,
                        created_at_ms, modified_at_ms, rating, content_rating, favourite, seen,
                        trashed_at_ms, url, annotation
                 FROM items WHERE id = ?1",
                [id.0],
                |r| {
                    let eagle_id: String = r.get(1)?;
                    let name: String = r.get(2)?;
                    let ext: String = r.get(3)?;
                    let kind_str: String = r.get(4)?;
                    let cr_str: String = r.get(12)?;
                    Ok(Item {
                        id: ItemId(r.get::<_, u32>(0)?),
                        eagle_id: EagleId(eagle_id),
                        name,
                        ext,
                        kind: parse_media_kind(&kind_str),
                        size_bytes: r.get::<_, i64>(5)?.max(0) as u64,
                        width: r.get::<_, i64>(6)?.max(0) as u32,
                        height: r.get::<_, i64>(7)?.max(0) as u32,
                        duration_ms: r.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u64),
                        created_at_ms: r.get(9)?,
                        modified_at_ms: r.get(10)?,
                        rating: r.get::<_, i64>(11)?.clamp(0, 5) as u8,
                        content_rating: ContentRating::from_str_or_unrated(&cr_str),
                        favourite: r.get::<_, i64>(13)? != 0,
                        seen: r.get::<_, i64>(14)? != 0,
                        trashed_at_ms: r.get(15)?,
                        url: r.get(16)?,
                        annotation: r.get(17)?,
                        blake3_hash: None,
                        phash: None,
                        thumbhash: None,
                        folders: Vec::new(),
                        tags: Vec::new(),
                        palettes: Vec::new(),
                        eagle_extra_json: None,
                    })
                },
            )
            .ok();

        let Some(mut item) = item_opt else {
            return Ok(None);
        };

        // Load folders.
        if let Ok(mut stmt) =
            conn.prepare("SELECT folder_id FROM item_folders WHERE item_id = ?1 ORDER BY position")
            && let Ok(rows) = stmt.query_map([id.0], |r| r.get::<_, u32>(0))
        {
            item.folders = rows.flatten().map(FolderId).collect();
        }
        if !excluded_folders.is_empty()
            && item
                .folders
                .iter()
                .any(|fid| excluded_folders.contains(fid))
        {
            return Ok(None);
        }

        // Load tags.
        if let Ok(mut stmt) = conn.prepare(
            "SELECT tag_id, suggested, source, updated_at_ms, confidence_bps
             FROM item_tags WHERE item_id = ?1 ORDER BY suggested ASC, tag_id ASC",
        ) && let Ok(rows) = stmt.query_map([id.0], |r| {
            Ok(TagAssignment {
                tag_id: TagId(r.get::<_, u32>(0)?),
                suggested: r.get::<_, i64>(1)? != 0,
                provenance: Provenance {
                    source: r.get(2)?,
                    updated_at_ms: r.get(3)?,
                    confidence_bps: r
                        .get::<_, Option<i64>>(4)?
                        .map(|v| v.clamp(0, 10_000) as u16),
                },
            })
        }) {
            item.tags = rows.flatten().collect();
        }

        // Load color palette.
        if let Ok(mut stmt) = conn.prepare(
            "SELECT r, g, b, ratio, oklab_bin
             FROM item_palettes WHERE item_id = ?1 ORDER BY rank ASC",
        ) && let Ok(rows) = stmt.query_map([id.0], |r| {
            Ok(ColorSwatch {
                r: r.get::<_, i64>(0)?.clamp(0, 255) as u8,
                g: r.get::<_, i64>(1)?.clamp(0, 255) as u8,
                b: r.get::<_, i64>(2)?.clamp(0, 255) as u8,
                ratio: r.get::<_, f64>(3)? as f32,
                oklab_bin: r.get::<_, i64>(4)?.clamp(0, u8::MAX as i64) as u8,
            })
        }) {
            item.palettes = rows.flatten().collect();
        }

        // Cache path hint for this item.
        {
            let mut hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
            hints.insert(
                item.id,
                (item.eagle_id.0.clone(), item.name.clone(), item.ext.clone()),
            );
        }

        // Build inspector extra metadata (folder hierarchy, OCR text, and similar palette matches).
        let ocr_row = phoenix_db::ocr::get_item_ocr(conn, item.id).ok().flatten();
        let mut extra = InspectorExtraMeta {
            total_tag_count: item.tags.len() as u32,
            // A library opened before migration 0018 ran has no comments table: none to show.
            comments: phoenix_db::comments::list_comments(conn, item.id).unwrap_or_default(),
            ocr_indexed: ocr_row.is_some(),
            ocr_text: ocr_row
                .filter(|r| r.has_text && !r.ocr_text.trim().is_empty())
                .map(|r| r.ocr_text),
            ..InspectorExtraMeta::default()
        };
        if let Some(&first_folder) = item.folders.first() {
            let fnames = self.folder_names.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((folder_name, parent_id, count)) = fnames.get(&first_folder) {
                extra.folder_name = Some((folder_name.clone(), *count));
                if let Some(pid) = parent_id
                    && let Some((parent_name, _, parent_count)) = fnames.get(pid)
                {
                    extra.parent_folder = Some((parent_name.clone(), *parent_count));
                }
            }
        }
        // Quick palette-based similar thumbnails (up to 5) plus real `similar_more_count` and
        // clickable `similar_items`, excluding locked folders.
        if let Some(dominant) = item.palettes.first() {
            // `dv_conn` has its own dedicated lock (independent of `aux_conn`), so reading
            // `current_data_version()` keeps the version stamp consistent with `FastCatalog`.
            let cur_dv = self.current_data_version();
            let fast_sim = self.with_fresh_catalog_dv(cur_dv, |cat| {
                cat.similar_by_rgb(
                    dominant.r,
                    dominant.g,
                    dominant.b,
                    item.id,
                    12,
                    excluded_folders,
                )
            });
            if let Some((sim_ids, more)) = fast_sim {
                extra.similar_more_count = more;
                for sim_id in sim_ids {
                    if extra.similar_items.len() >= 5 {
                        break;
                    }
                    if let Ok((eid, name, ext)) = conn.query_row(
                        "SELECT eagle_id, name, ext FROM items WHERE id = ?1",
                        [sim_id.0],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        },
                    ) && let Some(p) = self.resolve_thumb_on_disk(&eid, &name, &ext)
                    {
                        extra.similar_paths.push(p.clone());
                        extra.similar_items.push((sim_id, p));
                    }
                }
            } else {
                let locked_json = (!excluded_folders.is_empty()).then(|| {
                    let ids: Vec<u32> = excluded_folders.iter().map(|f| f.0).collect();
                    serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string())
                });
                let sql = if locked_json.is_some() {
                    "SELECT i.id, i.eagle_id, i.name, i.ext
                     FROM item_palettes ip
                     JOIN items i ON i.id = ip.item_id
                     WHERE ip.oklab_bin = ?1 AND i.id != ?2 AND i.trashed_at_ms IS NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM item_folders lif
                           WHERE lif.item_id = i.id
                             AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?3))
                       )
                     LIMIT 24"
                } else {
                    "SELECT i.id, i.eagle_id, i.name, i.ext
                     FROM item_palettes ip
                     JOIN items i ON i.id = ip.item_id
                     WHERE ip.oklab_bin = ?1 AND i.id != ?2 AND i.trashed_at_ms IS NULL
                     LIMIT 24"
                };
                if let Ok(mut stmt) = conn.prepare(sql) {
                    let map_row = |r: &rusqlite::Row<'_>| {
                        Ok((
                            ItemId(r.get::<_, u32>(0)?),
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    };
                    let rows_res = match locked_json.as_deref() {
                        Some(json) => {
                            stmt.query_map(params![dominant.oklab_bin, item.id.0, json], map_row)
                        }
                        None => stmt.query_map(params![dominant.oklab_bin, item.id.0], map_row),
                    };
                    if let Ok(rows) = rows_res {
                        let mut total_found = 0u32;
                        for (sim_id, eid, name, ext) in rows.flatten() {
                            total_found += 1;
                            if extra.similar_items.len() < 5
                                && let Some(p) = self.resolve_thumb_on_disk(&eid, &name, &ext)
                            {
                                extra.similar_paths.push(p.clone());
                                extra.similar_items.push((sim_id, p));
                            }
                        }
                        extra.similar_more_count =
                            total_found.saturating_sub(extra.similar_items.len() as u32);
                    }
                }
            }
        }

        Ok(Some((item, extra)))
    }

    /// Re-checks whether `<data_dir>/uploads` exists (e.g. created by `phoenixd` after desktop
    /// opened an adopted Eagle library).
    fn refresh_uploads_present(&self) {
        if !self.uploads_present.load(Ordering::Relaxed) && self.uploads_dir().is_dir() {
            self.uploads_present.store(true, Ordering::Release);
        }
    }

    /// Called when `data_version` moved (e.g. a foreign process such as `phoenixd` wrote to
    /// SQLite). Surgically evicts only affected items instead of wiping all 65,536
    /// `resolved_thumbs` entries.
    ///
    /// When `enable_catalog_recheck` has registered a library handle (always true in interactive
    /// desktop sessions), runs asynchronously on a coalesced background thread so UI-thread
    /// catalog freshness checks NEVER execute SQLite queries synchronously.
    fn on_foreign_commit(&self, cur_dv: i64) {
        #[cfg(test)]
        self.foreign_commit_triggers.fetch_add(1, Ordering::Relaxed);
        let handle = self
            .recheck
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some((weak, waker)) = handle {
            // Monotonic `fetch_max` + `SeqCst` Dekker handoff prevents older `cur_dv` values from
            // regressing `target_dv` backwards and closes the ARM64 store-load reordering window
            // against the worker's `running.store(false, SeqCst)` + `target_dv.load(SeqCst)`.
            self.foreign_thumb_sync_target_dv
                .fetch_max(cur_dv, Ordering::SeqCst);
            if self
                .foreign_thumb_sync_running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                let spawned = std::thread::Builder::new()
                    .name("suzaku-foreign-thumb-sync".into())
                    .spawn(move || {
                        loop {
                            let Some(lib) = weak.upgrade() else {
                                return;
                            };
                            let target = lib.foreign_thumb_sync_target_dv.load(Ordering::SeqCst);
                            let changed =
                                lib.sync_foreign_thumbnail_state_inner(Some(target), false);
                            if changed && let Some(ref wake) = waker {
                                wake();
                            }
                            if lib.foreign_thumb_sync_target_dv.load(Ordering::SeqCst) == target {
                                lib.foreign_thumb_sync_running
                                    .store(false, Ordering::SeqCst);
                                // Re-check once after releasing the flag so a concurrent
                                // `fetch_max` cannot be lost on weak memory models (ARM64).
                                if lib.foreign_thumb_sync_target_dv.load(Ordering::SeqCst) > target
                                    && lib
                                        .foreign_thumb_sync_running
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                        )
                                        .is_ok()
                                {
                                    continue;
                                }
                                break;
                            }
                        }
                    });
                if spawned.is_err() {
                    self.foreign_thumb_sync_running
                        .store(false, Ordering::SeqCst);
                }
            }
            return;
        }
        self.sync_foreign_thumbnail_state_inner(Some(cur_dv), false);
    }

    /// Surgically reconciles `resolved_thumbs` against external SQLite commits.
    ///
    /// - Pure local desktop writes (proven by `self.db`'s unchanged `PRAGMA data_version`)
    ///   advance the watermark without evicting `resolved_thumbs`.
    /// - All SQLite queries run on `self.thumb_sync_conn`, NEVER `self.dv_conn`, so
    ///   `current_data_version()` (~5 µs) is never blocked by table or index scans.
    /// - External commits query `items` via `idx_items_modified_at` (`>= watermark` with
    ///   equal-ms tie tracking via `watermark_ids`), check `(COUNT(*), MAX(id))` for external
    ///   deletes and `<= watermark` inserts, and verify recorded cached stamps against `items`
    ///   when `resolved_thumbs.len() <= SURGICAL_THUMB_INVALIDATION_LIMIT` so `<= watermark`
    ///   external updates never silently stay stale.
    /// - `last_thumb_dv_probe_ms` is published ONLY after eviction completes, closing the
    ///   CAS-before-eviction stale-read window for concurrent threads.
    fn sync_foreign_thumbnail_state_inner(
        &self,
        known_dv: Option<i64>,
        check_interval: bool,
    ) -> bool {
        let mut stale_asset_paths: Vec<PathBuf> = Vec::new();
        let mut saw_item_changes = false;

        {
            let mut sync = self
                .foreign_thumb_sync
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            if check_interval {
                let now_ms = self.opened_at.elapsed().as_millis() as u64 + 1;
                let prev = self.last_thumb_dv_probe_ms.load(Ordering::Acquire);
                if prev != 0 && now_ms.saturating_sub(prev) < FOREIGN_THUMB_PROBE_INTERVAL_MS {
                    return false;
                }
                // Defer coalesced probes while a bookkeeping commit is mid-seal so we never
                // mistake our own commit for a foreign one while `self.db` is briefly held.
                if self.bookkeeping_in_flight.load(Ordering::Acquire) > 0 {
                    return false;
                }
            }

            let cur_dv = match known_dv {
                Some(dv) => dv,
                None => {
                    #[cfg(test)]
                    self.thumb_dv_probe_count.fetch_add(1, Ordering::Relaxed);
                    self.current_data_version()
                }
            };

            let own = self.writer_commits.load(Ordering::SeqCst);
            if cur_dv <= sync.data_version {
                sync.writer_commits = own;
                let done_ms = self.opened_at.elapsed().as_millis() as u64 + 1;
                self.last_thumb_dv_probe_ms
                    .store(done_ms, Ordering::Release);
                return false;
            }

            // If desktop itself committed since the last check, probe `self.db`'s own
            // `PRAGMA data_version` (non-blocking `try_lock` to stay deadlock-free): SQLite
            // never bumps a connection's own `data_version` for its own commits, so an
            // unchanged `writer_dv` proves zero foreign commits interleaved.
            let mut observed_writer_dv: Option<i64> = None;
            let card_commits = self.local_cardinality_commits.load(Ordering::Acquire);
            if let Ok(db) = self.db.try_lock() {
                let cur_writer_dv = Self::data_version_of(db.conn());
                observed_writer_dv = Some(cur_writer_dv);
                if own > sync.writer_commits && cur_writer_dv == sync.writer_dv {
                    let cardinality_changed = card_commits != sync.cardinality_commits;
                    let (max_mod, wm_ids, maybe_count, max_id) = {
                        let conn = self
                            .thumb_sync_conn
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if cardinality_changed {
                            let (m, ids, count, mid) = Self::read_thumb_watermark(&conn);
                            (m, ids, Some(count), mid)
                        } else {
                            let (m, ids, mid) = Self::read_thumb_watermark_fast(&conn);
                            (m, ids, None, mid)
                        }
                    };
                    sync.data_version = cur_dv;
                    sync.writer_commits = own;
                    sync.cardinality_commits = card_commits;
                    sync.last_checked_modified_at_ms = max_mod;
                    sync.watermark_ids = wm_ids;
                    if let Some(count) = maybe_count {
                        sync.item_count = count;
                    }
                    sync.max_item_id = max_id;
                    let done_ms = self.opened_at.elapsed().as_millis() as u64 + 1;
                    self.last_thumb_dv_probe_ms
                        .store(done_ms, Ordering::Release);
                    return false;
                }
            } else if check_interval && own > sync.writer_commits {
                // Local writer holds `self.db` after committing; let the next coalesced window
                // verify `writer_dv` cleanly instead of misclassifying as foreign.
                return false;
            }

            let watermark = sync.last_checked_modified_at_ms;
            let prev_count = sync.item_count;
            let prev_max_id = sync.max_item_id;
            let use_ge = sync.watermark_ids.is_some();
            let limit = (SURGICAL_THUMB_INVALIDATION_LIMIT + 1) as i64;
            let query_limit = if use_ge {
                (SURGICAL_THUMB_INVALIDATION_LIMIT
                    + sync.watermark_ids.as_ref().map_or(0, HashSet::len)
                    + 1) as i64
            } else {
                limit
            };

            // Snapshot cached IDs & stamps (only when small) before locking `thumb_sync_conn` so
            // we never hold `resolved_thumbs` while querying SQLite.
            let small_cached_stamps: Option<Vec<(ItemId, Option<i64>)>> = {
                let thumbs = self
                    .resolved_thumbs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if thumbs.len() <= SURGICAL_THUMB_INVALIDATION_LIMIT && !thumbs.is_empty() {
                    let stamps = self
                        .thumb_modified_stamps
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    Some(
                        thumbs
                            .keys()
                            .map(|&id| (id, stamps.get(&id).copied()))
                            .collect(),
                    )
                } else {
                    None
                }
            };

            // `thumb_sync_conn` is a dedicated leaf read-only connection (never `dv_conn`, never
            // held while locking any other mutex), so querying here is deadlock-free and NEVER
            // blocks `current_data_version()` on the UI thread.
            let (delta_res, stats_res, inserted_ids_res, cached_db_stamps_res) = {
                let conn = self
                    .thumb_sync_conn
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let sql = if use_ge {
                    "SELECT id, modified_at_ms FROM items
                     WHERE modified_at_ms >= ?1
                     ORDER BY modified_at_ms DESC, id DESC
                     LIMIT ?2"
                } else {
                    "SELECT id, modified_at_ms FROM items
                     WHERE modified_at_ms > ?1
                     ORDER BY modified_at_ms DESC, id DESC
                     LIMIT ?2"
                };
                let delta: rusqlite::Result<Vec<(ItemId, i64)>> =
                    conn.prepare_cached(sql).and_then(|mut stmt| {
                        let rows = stmt.query_map(params![watermark, query_limit], |r| {
                            Ok((ItemId(r.get::<_, u32>(0)?), r.get::<_, i64>(1)?))
                        })?;
                        rows.collect()
                    });

                let max_id_res: rusqlite::Result<i64> =
                    conn.query_row("SELECT MAX(id) FROM items", [], |r| {
                        Ok(r.get::<_, Option<i64>>(0)?.unwrap_or(0))
                    });
                let count_res: rusqlite::Result<i64> =
                    conn.query_row("SELECT COUNT(*) FROM items", [], |r| r.get::<_, i64>(0));
                let stats: rusqlite::Result<(i64, i64)> =
                    count_res.and_then(|c| max_id_res.map(|m| (c, m)));

                let inserted_ids = match stats {
                    Ok((_, new_max_id)) if new_max_id > prev_max_id => conn
                        .prepare_cached("SELECT id FROM items WHERE id > ?1 LIMIT ?2")
                        .and_then(|mut stmt| {
                            let rows = stmt.query_map(params![prev_max_id, limit], |r| {
                                Ok(ItemId(r.get::<_, u32>(0)?))
                            })?;
                            rows.collect::<rusqlite::Result<Vec<ItemId>>>()
                        }),
                    _ => Ok(Vec::new()),
                };

                // Verify cached entries for `<= watermark` updates or external deletes when
                // the cached set is bounded.
                let cached_db_stamps = if let Some(ref entries) = small_cached_stamps {
                    let ids: Vec<u32> = entries.iter().map(|(id, _)| id.0).collect();
                    let json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into());
                    conn.prepare_cached(
                        "SELECT id, modified_at_ms FROM items
                         WHERE id IN (SELECT value FROM json_each(?1))",
                    )
                    .and_then(|mut stmt| {
                        let rows = stmt.query_map([json], |r| {
                            Ok((ItemId(r.get::<_, u32>(0)?), r.get::<_, i64>(1)?))
                        })?;
                        rows.collect::<rusqlite::Result<HashMap<ItemId, i64>>>()
                    })
                    .ok()
                } else {
                    None
                };

                (delta, stats, inserted_ids, cached_db_stamps)
            };

            let mut needs_full_clear = false;
            let mut to_evict: Vec<(ItemId, Option<i64>)> = Vec::new();
            let mut refresh_wm_from_db = false;

            match delta_res {
                Ok(rows) => {
                    let prev_wm_ids = sync.watermark_ids.as_ref();
                    let mut newly_changed: Vec<(ItemId, i64)> = Vec::new();
                    for (id, row_mod) in &rows {
                        if *row_mod == watermark && prev_wm_ids.is_some_and(|set| set.contains(id))
                        {
                            continue;
                        }
                        newly_changed.push((*id, *row_mod));
                    }
                    if newly_changed.len() > SURGICAL_THUMB_INVALIDATION_LIMIT {
                        needs_full_clear = true;
                        refresh_wm_from_db = true;
                    } else if !newly_changed.is_empty() {
                        saw_item_changes = true;
                        let new_max_mod =
                            rows.first().map_or(watermark, |&(_, m)| m.max(watermark));
                        if new_max_mod > watermark {
                            let new_set: HashSet<ItemId> = rows
                                .iter()
                                .take_while(|&&(_, m)| m == new_max_mod)
                                .map(|&(id, _)| id)
                                .collect();
                            sync.last_checked_modified_at_ms = new_max_mod;
                            sync.watermark_ids = (new_set.len()
                                <= SURGICAL_THUMB_INVALIDATION_LIMIT)
                                .then_some(new_set);
                        } else if let Some(ref mut set) = sync.watermark_ids {
                            for &(id, row_mod) in &newly_changed {
                                if row_mod == watermark {
                                    set.insert(id);
                                }
                            }
                            if set.len() > SURGICAL_THUMB_INVALIDATION_LIMIT {
                                sync.watermark_ids = None;
                            }
                        }
                        for (id, row_mod) in newly_changed {
                            to_evict.push((id, Some(row_mod)));
                        }
                    }
                }
                Err(_) => {
                    needs_full_clear = true;
                }
            }

            match inserted_ids_res {
                Ok(ids) if ids.len() > SURGICAL_THUMB_INVALIDATION_LIMIT => {
                    needs_full_clear = true;
                }
                Ok(ids) if !ids.is_empty() => {
                    saw_item_changes = true;
                    for id in ids {
                        to_evict.push((id, None));
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    needs_full_clear = true;
                }
            }

            let mut deleted_detected = false;
            match stats_res {
                Ok((new_count, new_max_id)) => {
                    if new_count < prev_count
                        || (new_count != prev_count && new_max_id <= prev_max_id)
                    {
                        deleted_detected = true;
                        saw_item_changes = true;
                    }
                    sync.item_count = new_count;
                    sync.max_item_id = new_max_id;
                }
                Err(_) => {
                    needs_full_clear = true;
                }
            }

            if !needs_full_clear {
                if let (Some(cached_entries), Some(db_map)) =
                    (small_cached_stamps.as_ref(), cached_db_stamps_res.as_ref())
                {
                    for &(id, recorded_stamp) in cached_entries {
                        match db_map.get(&id) {
                            None => {
                                // External `DELETE FROM items`: surgically evict this ID.
                                saw_item_changes = true;
                                to_evict.push((id, None));
                            }
                            Some(&db_mod) if recorded_stamp.is_some_and(|prev| prev != db_mod) => {
                                // External `<= watermark` update changed this item's stamp.
                                saw_item_changes = true;
                                to_evict.push((id, Some(db_mod)));
                            }
                            _ => {}
                        }
                    }
                } else if deleted_detected {
                    // Cache exceeds surgical check limit and rows were deleted externally:
                    // fall back to a safe clear so deleted items cannot remain cached.
                    needs_full_clear = true;
                }
            }

            if needs_full_clear {
                saw_item_changes = true;
                if refresh_wm_from_db {
                    let conn = self
                        .thumb_sync_conn
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let (max_mod, wm_ids, count, max_id) = Self::read_thumb_watermark(&conn);
                    sync.last_checked_modified_at_ms = max_mod;
                    sync.watermark_ids = wm_ids;
                    sync.item_count = count;
                    sync.max_item_id = max_id;
                }
                self.resolved_thumbs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                self.path_hints
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
            } else if !to_evict.is_empty() {
                let mut evicted_ids: Vec<ItemId> = Vec::new();
                {
                    let mut thumbs = self
                        .resolved_thumbs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let stamps = self
                        .thumb_modified_stamps
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    for (id, row_mod) in to_evict {
                        if let Some(m) = row_mod
                            && stamps.get(&id) == Some(&m)
                        {
                            continue;
                        }
                        evicted_ids.push(id);
                        if let Some(old_path) = thumbs.remove(&id) {
                            stale_asset_paths.push(old_path);
                        }
                    }
                }
                if !evicted_ids.is_empty() {
                    let mut hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
                    for id in evicted_ids {
                        hints.remove(&id);
                    }
                }
            }

            sync.data_version = cur_dv;
            sync.writer_commits = own;
            sync.cardinality_commits = card_commits;
            if let Some(wdv) = observed_writer_dv {
                sync.writer_dv = wdv;
            }
            // Publish the probe timestamp ONLY AFTER evictions are committed so concurrent
            // callers never skip past an in-progress invalidation.
            let done_ms = self.opened_at.elapsed().as_millis() as u64 + 1;
            self.last_thumb_dv_probe_ms
                .store(done_ms, Ordering::Release);
        }

        if saw_item_changes {
            self.refresh_uploads_present();
        }
        for old_path in &stale_asset_paths {
            crate::assets::invalidate_cached_path(old_path);
        }
        saw_item_changes || !stale_asset_paths.is_empty()
    }

    /// Coalesced foreign-commit check for the hot `resolve_thumb_for_item` path: within each
    /// [`FOREIGN_THUMB_PROBE_INTERVAL_MS`] window, lookups return after a single atomic load
    /// (zero mutex locks, zero `PRAGMA data_version`). At window expiry, concurrent callers
    /// synchronize under `foreign_thumb_sync` until eviction finishes.
    fn maybe_sync_foreign_thumbnail_state(&self) {
        let now_ms = self.opened_at.elapsed().as_millis() as u64 + 1;
        let prev = self.last_thumb_dv_probe_ms.load(Ordering::Acquire);
        if prev != 0 && now_ms.saturating_sub(prev) < FOREIGN_THUMB_PROBE_INTERVAL_MS {
            return;
        }
        let _ = self.sync_foreign_thumbnail_state_inner(None, true);
    }

    /// Forces an immediate foreign-commit check and surgical `resolved_thumbs` reconciliation
    /// (used by thumbnail mutation entry points and explicit refreshes).
    pub(crate) fn sync_foreign_thumbnail_state_now(&self) {
        let _ = self.sync_foreign_thumbnail_state_inner(None, false);
    }

    /// Resolves the read-only thumbnail path on disk for `id` (checks `resolved_thumbs` cache
    /// first, then disk, falling back to original media).
    pub fn resolve_thumb_for_item(&self, id: ItemId) -> Option<PathBuf> {
        self.maybe_sync_foreign_thumbnail_state();
        if let Some(cached) = self
            .resolved_thumbs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
        {
            return Some(cached);
        }
        // Cache miss slow path: refresh `uploads_present` in case an external process just
        // created `<data_dir>/uploads/` for a newly written custom thumbnail, and snapshot
        // `data_version` so a concurrent external commit cannot race a stale path into cache.
        let dv_before = self.current_data_version();
        self.refresh_uploads_present();
        let hint = {
            let hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
            hints.get(&id).cloned()
        };
        let (eagle_id, name, ext) = hint.or_else(|| self.fetch_hint_from_db(id))?;
        let resolved = self.resolve_thumb_on_disk(&eagle_id, &name, &ext)?;
        if self.current_data_version() == dv_before {
            let mut thumbs = self
                .resolved_thumbs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if thumbs.len() >= 65_536 {
                let drop_n = thumbs.len() / 2;
                let keys: Vec<ItemId> = thumbs.keys().take(drop_n).copied().collect();
                for k in keys {
                    thumbs.remove(&k);
                }
            }
            thumbs.insert(id, resolved.clone());
        }
        Some(resolved)
    }

    /// Resolves the read-only full-resolution media file on disk for `id`.
    pub fn resolve_original_for_item(&self, id: ItemId) -> Option<PathBuf> {
        let (eagle_id, name, ext) = self.item_path_hint(id)?;
        self.resolve_original_on_disk(&eagle_id, &name, &ext)
    }

    /// External applications must never edit a cached preview in place of a missing original.
    pub fn original_asset(&self, id: ItemId) -> Option<PathBuf> {
        let (eagle_id, name, ext) = self.item_path_hint(id)?;
        self.resolve_original_asset_only_on_disk(&eagle_id, &name, &ext)
    }

    /// Returns the Eagle identifier stored for `id` (used as portable key on moodboards).
    pub fn item_eagle_id(&self, id: ItemId) -> Option<String> {
        self.item_path_hint(id)
            .map(|(eagle_id, _, _)| eagle_id)
            .filter(|eid| !eid.trim().is_empty())
    }
}

/// Resolved local library metadata for one moodboard placement.
#[derive(Debug, Clone)]
pub struct BoardItemLookup {
    pub id: ItemId,
    pub name: String,
    pub ext: String,
    pub width: u32,
    pub height: u32,
    pub folders: Vec<FolderId>,
    pub path: Option<PathBuf>,
}

impl LiveLibrary {
    /// Resolves a board's portable `item_id` (Eagle id, or numeric id fallback) to its local
    /// library metadata, folder memberships, and best available image path on disk.
    pub fn lookup_board_item(&self, item_ref: &str) -> Option<BoardItemLookup> {
        let trimmed = item_ref.trim();
        if trimmed.is_empty() {
            return None;
        }
        let db = self.aux();
        let row: Option<(u32, String, String, String, u32, u32)> = db
            .conn()
            .query_row(
                "SELECT id, eagle_id, name, ext, width, height FROM items WHERE eagle_id = ?1 LIMIT 1",
                [trimmed],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get::<_, i64>(4)?.max(0) as u32,
                        r.get::<_, i64>(5)?.max(0) as u32,
                    ))
                },
            )
            .ok()
            .or_else(|| {
                let numeric = trimmed.parse::<u32>().ok()?;
                db.conn()
                    .query_row(
                        "SELECT id, eagle_id, name, ext, width, height FROM items WHERE id = ?1 LIMIT 1",
                        [numeric],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get::<_, i64>(4)?.max(0) as u32,
                                r.get::<_, i64>(5)?.max(0) as u32,
                            ))
                        },
                    )
                    .ok()
            });
        let (id, eagle_id, name, ext, width, height) = row?;
        let folders: Vec<FolderId> = db
            .conn()
            .prepare_cached("SELECT folder_id FROM item_folders WHERE item_id = ?1")
            .ok()
            .and_then(|mut stmt| {
                stmt.query_map([id], |r| r.get::<_, u32>(0).map(FolderId))
                    .ok()
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        drop(db);
        let path = self
            .resolve_original_on_disk(&eagle_id, &name, &ext)
            .or_else(|| self.resolve_thumb_on_disk(&eagle_id, &name, &ext));
        Some(BoardItemLookup {
            id: ItemId(id),
            name,
            ext,
            width,
            height,
            folders,
            path,
        })
    }

    /// Batched version of [`Self::lookup_board_item`]: resolves every distinct board `item_id`
    /// reference in two `json_each` SQLite queries on a dedicated read-only WAL connection so
    /// priming boards stays O(1) queries and never contends on `aux_conn`.
    pub fn lookup_board_items_batch(
        &self,
        item_refs: &[String],
    ) -> HashMap<String, BoardItemLookup> {
        self.lookup_board_items_batch_with_cache(item_refs, |_| None, || false)
    }

    /// Batched moodboard item lookup on a dedicated read-only WAL connection (`open_read_only`),
    /// reusing cached media paths from `known_path_for` (e.g. `DesktopState::item_media_paths`)
    /// and `self.resolved_thumbs` before probing disk, and aborting early when `should_abort`
    /// becomes `true`.
    pub fn lookup_board_items_batch_with_cache(
        &self,
        item_refs: &[String],
        known_path_for: impl Fn(ItemId) -> Option<PathBuf>,
        should_abort: impl Fn() -> bool,
    ) -> HashMap<String, BoardItemLookup> {
        self.try_lookup_board_items_batch_with_cache(item_refs, known_path_for, should_abort)
            .unwrap_or_default()
    }

    /// Fallible variant of [`Self::lookup_board_items_batch_with_cache`] that returns `None` when
    /// a transient SQLite error occurs or the lookup is aborted, so callers never cache transient
    /// lookup failures as missing items.
    pub fn try_lookup_board_items_batch_with_cache(
        &self,
        item_refs: &[String],
        known_path_for: impl Fn(ItemId) -> Option<PathBuf>,
        should_abort: impl Fn() -> bool,
    ) -> Option<HashMap<String, BoardItemLookup>> {
        let mut unique: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for raw in item_refs {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                unique.push(trimmed);
            }
        }
        if unique.is_empty() {
            return Some(HashMap::new());
        }
        if should_abort() {
            return None;
        }

        type BoardRowTuple = (u32, String, String, String, u32, u32);
        type BoardQueryBatch = (
            HashMap<String, BoardRowTuple>,
            Vec<u32>,
            HashMap<u32, Vec<FolderId>>,
        );
        let query_on = |conn: &rusqlite::Connection| -> std::result::Result<BoardQueryBatch, ()> {
            let mut by_ref: HashMap<String, BoardRowTuple> = HashMap::new();
            let refs_json = serde_json::to_string(&unique).map_err(|_| ())?;
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, eagle_id, name, ext, width, height
                     FROM items
                     WHERE eagle_id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(|_| ())?;
            let rows = stmt
                .query_map([refs_json], |r| {
                    Ok((
                        r.get::<_, u32>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?.max(0) as u32,
                        r.get::<_, i64>(5)?.max(0) as u32,
                    ))
                })
                .map_err(|_| ())?;
            for row in rows {
                let row = row.map_err(|_| ())?;
                by_ref.insert(row.1.clone(), row);
            }
            let numeric: Vec<u32> = unique
                .iter()
                .filter(|raw| !by_ref.contains_key(**raw))
                .filter_map(|raw| raw.parse::<u32>().ok())
                .collect();
            if !numeric.is_empty() {
                let num_json = serde_json::to_string(&numeric).map_err(|_| ())?;
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, eagle_id, name, ext, width, height
                         FROM items
                         WHERE id IN (SELECT CAST(value AS INTEGER) FROM json_each(?1))",
                    )
                    .map_err(|_| ())?;
                let rows = stmt
                    .query_map([num_json], |r| {
                        Ok((
                            r.get::<_, u32>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?.max(0) as u32,
                            r.get::<_, i64>(5)?.max(0) as u32,
                        ))
                    })
                    .map_err(|_| ())?;
                for row in rows {
                    let row = row.map_err(|_| ())?;
                    by_ref.insert(row.0.to_string(), row);
                }
            }

            let mut item_ids: Vec<u32> = by_ref.values().map(|r| r.0).collect();
            item_ids.sort_unstable();
            item_ids.dedup();
            let mut folders_by_item: HashMap<u32, Vec<FolderId>> = HashMap::new();
            if !item_ids.is_empty() {
                let ids_json = serde_json::to_string(&item_ids).map_err(|_| ())?;
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT item_id, folder_id
                         FROM item_folders
                         WHERE item_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?1))",
                    )
                    .map_err(|_| ())?;
                let rows = stmt
                    .query_map([ids_json], |r| {
                        Ok((r.get::<_, u32>(0)?, FolderId(r.get::<_, u32>(1)?)))
                    })
                    .map_err(|_| ())?;
                for row in rows {
                    let (item_id, fid) = row.map_err(|_| ())?;
                    folders_by_item.entry(item_id).or_default().push(fid);
                }
            }
            Ok((by_ref, item_ids, folders_by_item))
        };

        // Prefer a dedicated read-only WAL connection so board hydration never waits behind
        // unrelated `aux_conn` callers. Fall back to `aux()` only if opening fails.
        let (by_ref, item_ids, mut folders_by_item) = match open_read_only(&self.db_path) {
            Ok(conn) => query_on(&conn).ok()?,
            Err(_) => {
                let db = self.aux();
                query_on(db.conn()).ok()?
            }
        };
        if should_abort() {
            return None;
        }
        if by_ref.is_empty() {
            return Some(HashMap::new());
        }

        // Snapshot already-resolved thumbnail paths in a single leaf lock acquisition (never held
        // while querying SQLite or probing disk).
        let mut cached_thumbs: HashMap<ItemId, PathBuf> = {
            let thumbs = self
                .resolved_thumbs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            item_ids
                .iter()
                .filter_map(|&id| {
                    let item_id = ItemId(id);
                    thumbs.get(&item_id).map(|p| (item_id, p.clone()))
                })
                .collect()
        };

        let mut out = HashMap::with_capacity(by_ref.len());
        for (raw, (id, eagle_id, name, ext, width, height)) in by_ref {
            if should_abort() {
                return None;
            }
            let item_id = ItemId(id);
            let folders = folders_by_item.remove(&id).unwrap_or_default();
            let path = known_path_for(item_id)
                .or_else(|| cached_thumbs.remove(&item_id))
                .or_else(|| {
                    #[cfg(test)]
                    self.board_disk_probe_count.fetch_add(1, Ordering::Relaxed);
                    self.resolve_original_on_disk(&eagle_id, &name, &ext)
                        .or_else(|| self.resolve_thumb_on_disk(&eagle_id, &name, &ext))
                });
            out.insert(
                raw,
                BoardItemLookup {
                    id: item_id,
                    name,
                    ext,
                    width,
                    height,
                    folders,
                    path,
                },
            );
        }
        Some(out)
    }

    #[cfg(test)]
    pub(crate) fn lock_aux_for_test(&self) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
        self.aux_conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn insert_resolved_thumb_for_test(&self, id: ItemId, path: PathBuf) {
        self.resolved_thumbs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, path);
    }

    #[cfg(test)]
    pub(crate) fn board_disk_probe_count_for_test(&self) -> u64 {
        self.board_disk_probe_count.load(Ordering::Relaxed)
    }

    /// Lightweight visibility check for moodboard sidebar counts and closed-board placement:
    /// returns the subset of `item_refs` (Eagle IDs or numeric item IDs) that exist in `items`
    /// and do NOT belong to any folder in `locked_folders`. Never loads item metadata or touches
    /// disk.
    pub fn visible_board_item_refs(
        &self,
        item_refs: &[String],
        locked_folders: &[FolderId],
    ) -> HashSet<String> {
        let mut visible_sticky = false;
        let mut unique: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for raw in item_refs {
            let trimmed = raw.trim();
            if trimmed == phoenix_core::board::BOARD_NOTE_ITEM_ID {
                visible_sticky = true;
                continue;
            }
            if !trimmed.is_empty() && seen.insert(trimmed) {
                unique.push(trimmed);
            }
        }
        if unique.is_empty() {
            let mut out = HashSet::new();
            if visible_sticky {
                out.insert(phoenix_core::board::BOARD_NOTE_ITEM_ID.to_string());
            }
            return out;
        }
        let locked_ids: Vec<u32> = locked_folders.iter().map(|f| f.0).collect();
        let Ok(locked_json) = serde_json::to_string(&locked_ids) else {
            let mut out = HashSet::new();
            if visible_sticky {
                out.insert(phoenix_core::board::BOARD_NOTE_ITEM_ID.to_string());
            }
            return out;
        };

        let query_on = |conn: &rusqlite::Connection| {
            let mut visible = HashSet::new();
            if visible_sticky {
                visible.insert(phoenix_core::board::BOARD_NOTE_ITEM_ID.to_string());
            }
            let mut matched_refs = HashSet::new();

            if let Ok(refs_json) = serde_json::to_string(&unique)
                && let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT i.eagle_id,
                            EXISTS(
                                SELECT 1 FROM item_folders f
                                WHERE f.item_id = i.id
                                  AND f.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
                            )
                     FROM items i
                     WHERE i.eagle_id IN (SELECT value FROM json_each(?1))",
                )
                && let Ok(rows) = stmt.query_map([&refs_json, &locked_json], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
                })
            {
                for (eagle_id, is_locked) in rows.flatten() {
                    matched_refs.insert(eagle_id.clone());
                    if !is_locked {
                        visible.insert(eagle_id);
                    }
                }
            }

            let numeric: Vec<u32> = unique
                .iter()
                .filter(|raw| !matched_refs.contains(**raw))
                .filter_map(|raw| raw.parse::<u32>().ok())
                .collect();
            if !numeric.is_empty()
                && let Ok(num_json) = serde_json::to_string(&numeric)
                && let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT i.id,
                            EXISTS(
                                SELECT 1 FROM item_folders f
                                WHERE f.item_id = i.id
                                  AND f.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
                            )
                     FROM items i
                     WHERE i.id IN (SELECT CAST(value AS INTEGER) FROM json_each(?1))",
                )
                && let Ok(rows) = stmt.query_map([&num_json, &locked_json], |r| {
                    Ok((r.get::<_, u32>(0)?, r.get::<_, bool>(1)?))
                })
            {
                for (id, is_locked) in rows.flatten() {
                    if !is_locked {
                        visible.insert(id.to_string());
                    }
                }
            }
            visible
        };

        match open_read_only(&self.db_path) {
            Ok(conn) => query_on(&conn),
            Err(_) => {
                let db = self.aux();
                query_on(db.conn())
            }
        }
    }

    fn item_path_hint(&self, id: ItemId) -> Option<(String, String, String)> {
        let hint = {
            let hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
            hints.get(&id).cloned()
        };
        hint.or_else(|| self.fetch_hint_from_db(id))
    }

    fn fetch_hint_from_db(&self, id: ItemId) -> Option<(String, String, String)> {
        let db = self.aux();
        let res = db
            .conn()
            .query_row(
                "SELECT eagle_id, name, ext FROM items WHERE id = ?1",
                [id.0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        if let Some(ref h) = res {
            let mut hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
            hints.insert(id, h.clone());
        }
        res
    }

    /// Thumbnail for a grid cell. Returns `None` for non-image formats without a rendered
    /// sidecar (PDF, audio, archives, ...) so the UI can draw a format badge card instead of
    /// trying to decode them. Checks Suzaku's own `uploads/<id>.info` before the adopted Eagle
    /// directory so custom thumbnails override Eagle previews without touching the Eagle library.
    fn resolve_thumb_on_disk(&self, eagle_id: &str, name: &str, ext: &str) -> Option<PathBuf> {
        let dirs = self.info_dirs(eagle_id);
        let mut fallback_asset: Option<PathBuf> = None;
        for info_dir in dirs {
            // Fast path: probe the usual file names directly (a few `stat`s) before paying for a
            // `read_dir` per cell, which dominates page loads on Windows NTFS.
            if let Some(thumb) = named_thumbnail(&info_dir, name) {
                return Some(thumb);
            }
            if fallback_asset.is_none()
                && is_decodable_image_ext(ext)
                && let Some(orig) = named_original(&info_dir, name, ext)
            {
                fallback_asset = Some(orig);
            }
            let found = scan_info_dir(&info_dir, name, ext);
            if let Some(thumb) = found.thumbnail {
                return Some(thumb);
            }
            if fallback_asset.is_none() {
                fallback_asset = found.asset.filter(|asset| path_is_decodable_image(asset));
            }
        }
        fallback_asset
    }

    /// Original media on disk, whatever its format. Tolerates renamed items, special characters
    /// and alternate extensions by matching against the real directory listing.
    fn resolve_original_on_disk(&self, eagle_id: &str, name: &str, ext: &str) -> Option<PathBuf> {
        let mut fallback_thumb: Option<PathBuf> = None;
        for info_dir in self.info_dirs(eagle_id) {
            if let Some(orig) = named_original(&info_dir, name, ext) {
                return Some(orig);
            }
            let found = scan_info_dir(&info_dir, name, ext);
            if let Some(asset) = found.asset {
                return Some(asset);
            }
            if fallback_thumb.is_none() {
                fallback_thumb = found.thumbnail;
            }
        }
        fallback_thumb
    }

    /// Original media on disk without falling back to the thumbnail sidecar. Unlike
    /// [`Self::resolve_original_on_disk`], returns `None` when only a thumbnail exists, while still
    /// resolving legitimate originals whose own name ends in `_thumbnail`.
    pub(crate) fn resolve_original_asset_only_on_disk(
        &self,
        eagle_id: &str,
        name: &str,
        ext: &str,
    ) -> Option<PathBuf> {
        for info_dir in self.info_dirs(eagle_id) {
            if let Some(orig) = named_original(&info_dir, name, ext) {
                return Some(orig);
            }
            if let Some(asset) = scan_info_dir(&info_dir, name, ext).asset {
                return Some(asset);
            }
        }
        None
    }

    /// The `.info` directories of `eagle_id` in priority order: Suzaku's own copy under
    /// `<data_dir>/uploads/` first (when present), followed by the adopted Eagle library's
    /// `images/<eagle_id>.info` (read-only). Checking both lets a custom thumbnail live in
    /// `uploads/` without shadowing an adopted Eagle original.
    fn info_dirs(&self, eagle_id: &str) -> Vec<PathBuf> {
        if !is_plain_file_name(eagle_id) {
            return Vec::new();
        }
        let mut dirs = Vec::with_capacity(2);
        if self.uploads_present.load(Ordering::Relaxed) {
            let own = self.uploads_dir().join(format!("{eagle_id}.info"));
            if own.is_dir() {
                dirs.push(own);
            }
        }
        if let Some(root) = self.library_root.as_ref() {
            dirs.push(root.join("images").join(format!("{eagle_id}.info")));
        }
        dirs
    }

    /// Marks `<data_dir>/uploads/` as populated so `info_dirs` checks it (used when writing a
    /// fallback funscript sidecar for an adopted item in a read-only library).
    pub(crate) fn mark_uploads_present(&self) {
        self.uploads_present.store(true, Ordering::Relaxed);
    }

    /// Looks up `(eagle_id, name, ext)` for `id` and returns its `.info` directories.
    pub(crate) fn info_dirs_for_item(&self, id: ItemId) -> Vec<PathBuf> {
        let db = self.aux();
        let eagle_id: Option<String> = db
            .conn()
            .query_row("SELECT eagle_id FROM items WHERE id = ?1", [id.0], |r| {
                r.get(0)
            })
            .ok();
        eagle_id.map(|eid| self.info_dirs(&eid)).unwrap_or_default()
    }

    /// The highest-priority `.info` directory of `eagle_id` (used where a single dir is needed).
    #[allow(dead_code)]
    fn info_dir(&self, eagle_id: &str) -> Option<PathBuf> {
        self.info_dirs(eagle_id).into_iter().next()
    }

    /// Reads the item's thumbnail-relevant metadata from the auxiliary reader.
    fn load_thumb_item_state(&self, id: ItemId) -> phoenix_core::Result<ThumbItemState> {
        let db = self.aux();
        let (eagle_id, name, ext, kind_str, phash): (String, String, String, String, Option<i64>) =
            db.conn()
                .query_row(
                    "SELECT eagle_id, name, ext, kind, phash FROM items WHERE id = ?1",
                    [id.0],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .map_err(|_| {
                    phoenix_core::PhoenixError::NotFound(format!("item {} not found", id.0))
                })?;
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT r, g, b, ratio, oklab_bin FROM item_palettes \
                 WHERE item_id = ?1 ORDER BY rank ASC",
            )
            .map_err(|e| storage_error(format!("prepare item palettes: {e}")))?;
        let palettes = stmt
            .query_map([id.0], |r| {
                Ok(ColorSwatch {
                    r: r.get::<_, i64>(0)? as u8,
                    g: r.get::<_, i64>(1)? as u8,
                    b: r.get::<_, i64>(2)? as u8,
                    ratio: r.get::<_, f64>(3)? as f32,
                    oklab_bin: r.get::<_, i64>(4)? as u8,
                })
            })
            .map_err(|e| storage_error(format!("read item palettes: {e}")))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| storage_error(format!("collect item palettes: {e}")))?;
        let kind = match kind_str.as_str() {
            "image" => MediaKind::Image,
            "animated_image" => MediaKind::AnimatedImage,
            "video" => MediaKind::Video,
            _ => MediaKind::Other,
        };
        Ok(ThumbItemState {
            eagle_id,
            name,
            ext,
            kind,
            phash: phash.map(|v| v as u64),
            palettes,
        })
    }

    fn map_custom_thumb_err(
        err: phoenix_media::custom_thumb::CustomThumbError,
    ) -> phoenix_core::PhoenixError {
        match err {
            phoenix_media::custom_thumb::CustomThumbError::Forbidden(msg) => {
                phoenix_core::PhoenixError::InvalidInput(msg)
            }
            phoenix_media::custom_thumb::CustomThumbError::Unreachable(msg)
            | phoenix_media::custom_thumb::CustomThumbError::Io(msg) => storage_error(msg),
        }
    }

    /// Commits thumbnail palette + perceptual hash + `modified_at_ms`, updates resolved caches
    /// and persistent path index, invalidates folder covers, and seals `FastCatalog` in place.
    fn commit_thumbnail_metadata(
        &self,
        id: ItemId,
        new_path: Option<&PathBuf>,
        phash: Option<u64>,
        palettes: &[ColorSwatch],
        clear_phash_when_none: bool,
    ) -> phoenix_core::Result<i64> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let (stamp, own_post_dv, modified) = {
            let mut db = self.lock_writer_ready()?;
            let (tx, stamp) = self.begin_write(db.conn_mut())?;
            let modified = phoenix_db::items::next_item_stamp(&tx, now)
                .map_err(|e| storage_error(format!("next item stamp: {e}")))?;
            if clear_phash_when_none {
                tx.execute(
                    "UPDATE items SET phash = ?1, modified_at_ms = ?2 WHERE id = ?3",
                    params![phash.map(|p| p as i64), modified, id.0],
                )
                .map_err(|e| storage_error(format!("update item thumbnail: {e}")))?;
            } else if let Some(phash) = phash {
                tx.execute(
                    "UPDATE items SET phash = ?1, modified_at_ms = ?2 WHERE id = ?3",
                    params![phash as i64, modified, id.0],
                )
                .map_err(|e| storage_error(format!("update item custom thumbnail: {e}")))?;
            } else {
                tx.execute(
                    "UPDATE items SET modified_at_ms = ?1 WHERE id = ?2",
                    params![modified, id.0],
                )
                .map_err(|e| storage_error(format!("update item custom thumbnail: {e}")))?;
            }
            tx.execute("DELETE FROM item_palettes WHERE item_id = ?1", [id.0])
                .map_err(|e| storage_error(format!("clear item palettes: {e}")))?;
            for (rank, sw) in palettes.iter().enumerate() {
                tx.execute(
                    "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        id.0,
                        rank as i64,
                        i64::from(sw.r),
                        i64::from(sw.g),
                        i64::from(sw.b),
                        f64::from(sw.ratio),
                        i64::from(sw.oklab_bin)
                    ],
                )
                .map_err(|e| storage_error(format!("insert item palette: {e}")))?;
            }
            tx.commit()
                .map_err(|e| storage_error(format!("commit thumbnail metadata: {e}")))?;
            let own_post_dv = self.seal_own_commit(&db, stamp);
            (stamp, own_post_dv, modified)
        };
        {
            let mut cache = self
                .resolved_thumbs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(path) = new_path {
                cache.insert(id, path.clone());
            } else {
                cache.remove(&id);
            }
        }
        {
            let mut stamps = self
                .thumb_modified_stamps
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            stamps.insert(id, modified);
        }
        if let Some(idx_path) = &self.thumb_index_path {
            if let Some(path) = new_path {
                crate::fast_tile_cache::append_thumb_paths(idx_path, &[(id, path.clone())]);
            } else {
                crate::fast_tile_cache::remove_thumb_paths(idx_path, &[id]);
            }
        }
        self.invalidate_folder_covers_for_items(&[id]);
        self.patch_catalog_sealed(stamp, own_post_dv, |cat| {
            cat.set_palettes(id, palettes, modified);
        });
        Ok(modified)
    }

    /// Replaces or sets a custom thumbnail for `id` using a decoded image. Always writes into
    /// Suzaku's own `<data_dir>/uploads/<eagle_id>.info/` via [`phoenix_media::custom_thumb`]
    /// (never into an adopted Eagle library), updates dominant OKLab palettes, perceptual hash,
    /// and `modified_at_ms`, and updates the resolved thumbnail caches so the grid, viewer,
    /// inspector, and mobile clients refresh.
    pub fn set_custom_thumbnail_from_image(
        &self,
        id: ItemId,
        image: &image::DynamicImage,
    ) -> phoenix_core::Result<CustomThumbUpdate> {
        let probe = phoenix_media::ingest::probe_image(image);
        let thumb = probe.thumb.as_ref().ok_or_else(|| {
            phoenix_core::PhoenixError::Storage("could not encode custom thumbnail".into())
        })?;
        self.sync_foreign_thumbnail_state_now();
        let old_path = self.resolve_thumb_for_item(id);
        let state = self.load_thumb_item_state(id)?;

        let target = phoenix_media::custom_thumb::CustomThumbTarget {
            data_dir: &self.layout.data_dir,
            library_root: self.library_root.as_deref(),
            require_existing_data_dir: self.layout.portable,
            eagle_id: &state.eagle_id,
            item_name: &state.name,
            item_ext: &state.ext,
        };
        let prev_sidecar = phoenix_media::custom_thumb::read_uploads_thumbnail_sidecar(
            &target,
            crate::undo::MAX_UNDO_THUMB_BYTES,
        )
        .map_err(Self::map_custom_thumb_err)?;
        let written = phoenix_media::custom_thumb::write_custom_thumb(&target, thumb)
            .map_err(Self::map_custom_thumb_err)?;
        self.uploads_present.store(true, Ordering::Release);

        let new_phash = probe.phash.or(state.phash);
        let palettes = probe.palettes;
        let _modified =
            self.commit_thumbnail_metadata(id, Some(&written), probe.phash, &palettes, false)?;

        // Omit undo recording whenever either sidecar exceeds MAX_UNDO_THUMB_BYTES so an
        // oversized existing sidecar is never confused with `Missing` and deleted on Undo.
        let (undo_before, undo_after) = if thumb.bytes.len() > crate::undo::MAX_UNDO_THUMB_BYTES {
            (None, None)
        } else {
            match prev_sidecar {
                phoenix_media::custom_thumb::SidecarRead::TooLarge => (None, None),
                phoenix_media::custom_thumb::SidecarRead::Missing => (
                    Some(crate::undo::ThumbnailSnapshot {
                        uploads_thumb: None,
                        phash: state.phash,
                        palettes: state.palettes.iter().map(Into::into).collect(),
                    }),
                    Some(crate::undo::ThumbnailSnapshot {
                        uploads_thumb: Some(crate::undo::SavedUploadsThumb {
                            ext: thumb.ext.to_string(),
                            bytes: thumb.bytes.clone(),
                        }),
                        phash: new_phash,
                        palettes: palettes.iter().map(Into::into).collect(),
                    }),
                ),
                phoenix_media::custom_thumb::SidecarRead::Present(s) => (
                    Some(crate::undo::ThumbnailSnapshot {
                        uploads_thumb: Some(crate::undo::SavedUploadsThumb {
                            ext: s.ext,
                            bytes: s.bytes,
                        }),
                        phash: state.phash,
                        palettes: state.palettes.iter().map(Into::into).collect(),
                    }),
                    Some(crate::undo::ThumbnailSnapshot {
                        uploads_thumb: Some(crate::undo::SavedUploadsThumb {
                            ext: thumb.ext.to_string(),
                            bytes: thumb.bytes.clone(),
                        }),
                        phash: new_phash,
                        palettes: palettes.iter().map(Into::into).collect(),
                    }),
                ),
            }
        };

        Ok(CustomThumbUpdate {
            item_id: id,
            old_path,
            new_path: Some(written),
            palettes,
            undo_before,
            undo_after,
        })
    }

    /// Reads an image file from `source_path` and sets it as the custom thumbnail for `id`.
    pub fn set_custom_thumbnail_from_path(
        &self,
        id: ItemId,
        source_path: &Path,
    ) -> phoenix_core::Result<CustomThumbUpdate> {
        let decoded =
            phoenix_media::ingest::decode_oriented_file(source_path).ok_or_else(|| {
                phoenix_core::PhoenixError::InvalidInput(format!(
                    "could not decode image: {}",
                    source_path.display()
                ))
            })?;
        self.set_custom_thumbnail_from_image(id, &decoded)
    }

    /// Resets any custom thumbnail or video cover on `id` back to the default auto-generated
    /// thumbnail/poster, perceptual hash, and palette. Removes custom overrides under
    /// `<data_dir>/uploads/<eagle_id>.info/` via [`phoenix_media::custom_thumb`] without ever
    /// modifying adopted Eagle libraries or original files (even originals named `*_thumbnail.*`).
    pub fn reset_custom_thumbnail(&self, id: ItemId) -> phoenix_core::Result<CustomThumbUpdate> {
        self.sync_foreign_thumbnail_state_now();
        let old_path = self.resolve_thumb_for_item(id);
        let state = self.load_thumb_item_state(id)?;

        let target = phoenix_media::custom_thumb::CustomThumbTarget {
            data_dir: &self.layout.data_dir,
            library_root: self.library_root.as_deref(),
            require_existing_data_dir: self.layout.portable,
            eagle_id: &state.eagle_id,
            item_name: &state.name,
            item_ext: &state.ext,
        };
        let prev_sidecar = phoenix_media::custom_thumb::read_uploads_thumbnail_sidecar(
            &target,
            crate::undo::MAX_UNDO_THUMB_BYTES,
        )
        .map_err(Self::map_custom_thumb_err)?;

        let original = self
            .resolve_original_asset_only_on_disk(&state.eagle_id, &state.name, &state.ext)
            .and_then(|p| p.canonicalize().ok());
        let owned = original.as_deref().is_some_and(|orig| {
            self.uploads_dir()
                .canonicalize()
                .is_ok_and(|uploads| orig.starts_with(uploads))
        });

        // Probe the original before mutating disk so a failed thumbnail/cover regeneration never
        // leaves a Suzaku-owned media item without a thumbnail.
        let mut probe = original.as_deref().and_then(|orig| match state.kind {
            MediaKind::Video => phoenix_media::ingest::probe_video(
                &phoenix_media::video::FfmpegVideoPipeline::new(),
                orig,
            ),
            MediaKind::Image | MediaKind::AnimatedImage => {
                phoenix_media::ingest::probe_image_file(orig)
            }
            MediaKind::Other => None,
        });
        if owned
            && matches!(
                state.kind,
                MediaKind::Video | MediaKind::Image | MediaKind::AnimatedImage
            )
            && probe.as_ref().and_then(|p| p.thumb.as_ref()).is_none()
        {
            return Err(storage_error(
                if state.kind == MediaKind::Video {
                    "Could not regenerate default video cover (make sure ffmpeg is installed and the video is readable)."
                } else {
                    "Could not regenerate default thumbnail from the original image."
                }
                .into(),
            ));
        }

        let (new_path, after_sidecar, after_too_large) = if owned {
            if let Some(thumb) = probe.as_ref().and_then(|p| p.thumb.as_ref()) {
                let written = phoenix_media::custom_thumb::write_custom_thumb(&target, thumb)
                    .map_err(Self::map_custom_thumb_err)?;
                self.uploads_present.store(true, Ordering::Release);
                if thumb.bytes.len() > crate::undo::MAX_UNDO_THUMB_BYTES {
                    (Some(written), None, true)
                } else {
                    (
                        Some(written),
                        Some(crate::undo::SavedUploadsThumb {
                            ext: thumb.ext.to_string(),
                            bytes: thumb.bytes.clone(),
                        }),
                        false,
                    )
                }
            } else {
                let _ = phoenix_media::custom_thumb::remove_custom_thumbnails(&target)
                    .map_err(Self::map_custom_thumb_err)?;
                (
                    self.resolve_thumb_on_disk(&state.eagle_id, &state.name, &state.ext),
                    None,
                    false,
                )
            }
        } else {
            let _ = phoenix_media::custom_thumb::remove_custom_thumbnails(&target)
                .map_err(Self::map_custom_thumb_err)?;
            (
                self.resolve_thumb_on_disk(&state.eagle_id, &state.name, &state.ext),
                None,
                false,
            )
        };

        // For an adopted Eagle item whose original couldn't be probed directly (e.g. a video
        // without ffmpeg), still restore palettes from Eagle's own sidecar thumbnail.
        if probe.is_none()
            && !owned
            && let Some(ref thumb_path) = new_path
            && let Some(mut thumb_probe) = phoenix_media::ingest::probe_image_file(thumb_path)
        {
            if state.kind == MediaKind::Video {
                thumb_probe.phash = None;
            }
            probe = Some(thumb_probe);
        }

        let (palettes, new_phash) = match probe {
            Some(p) => (p.palettes, p.phash),
            None => (Vec::new(), None),
        };

        let _modified =
            self.commit_thumbnail_metadata(id, new_path.as_ref(), new_phash, &palettes, true)?;

        let (undo_before, undo_after) = if after_too_large {
            (None, None)
        } else {
            match prev_sidecar {
                phoenix_media::custom_thumb::SidecarRead::TooLarge => (None, None),
                phoenix_media::custom_thumb::SidecarRead::Missing => (
                    Some(crate::undo::ThumbnailSnapshot {
                        uploads_thumb: None,
                        phash: state.phash,
                        palettes: state.palettes.iter().map(Into::into).collect(),
                    }),
                    Some(crate::undo::ThumbnailSnapshot {
                        uploads_thumb: after_sidecar,
                        phash: new_phash,
                        palettes: palettes.iter().map(Into::into).collect(),
                    }),
                ),
                phoenix_media::custom_thumb::SidecarRead::Present(s) => (
                    Some(crate::undo::ThumbnailSnapshot {
                        uploads_thumb: Some(crate::undo::SavedUploadsThumb {
                            ext: s.ext,
                            bytes: s.bytes,
                        }),
                        phash: state.phash,
                        palettes: state.palettes.iter().map(Into::into).collect(),
                    }),
                    Some(crate::undo::ThumbnailSnapshot {
                        uploads_thumb: after_sidecar,
                        phash: new_phash,
                        palettes: palettes.iter().map(Into::into).collect(),
                    }),
                ),
            }
        };

        Ok(CustomThumbUpdate {
            item_id: id,
            old_path,
            new_path,
            palettes,
            undo_before,
            undo_after,
        })
    }

    /// Restores a captured [`crate::undo::ThumbnailSnapshot`] during Desktop Undo/Redo.
    pub fn restore_thumbnail_snapshot(
        &self,
        id: ItemId,
        snap: &crate::undo::ThumbnailSnapshot,
    ) -> phoenix_core::Result<CustomThumbUpdate> {
        self.sync_foreign_thumbnail_state_now();
        let old_path = self.resolve_thumb_for_item(id);
        let state = self.load_thumb_item_state(id)?;

        let target = phoenix_media::custom_thumb::CustomThumbTarget {
            data_dir: &self.layout.data_dir,
            library_root: self.library_root.as_deref(),
            require_existing_data_dir: self.layout.portable,
            eagle_id: &state.eagle_id,
            item_name: &state.name,
            item_ext: &state.ext,
        };

        let new_path = if let Some(ref saved) = snap.uploads_thumb {
            let written = phoenix_media::custom_thumb::write_custom_thumbnail_bytes(
                &target,
                &saved.ext,
                &saved.bytes,
            )
            .map_err(Self::map_custom_thumb_err)?;
            self.uploads_present.store(true, Ordering::Release);
            Some(written)
        } else {
            let _ = phoenix_media::custom_thumb::remove_custom_thumbnails(&target)
                .map_err(Self::map_custom_thumb_err)?;
            self.resolve_thumb_on_disk(&state.eagle_id, &state.name, &state.ext)
        };

        let palettes = snap.color_swatches();
        let _modified =
            self.commit_thumbnail_metadata(id, new_path.as_ref(), snap.phash, &palettes, true)?;

        Ok(CustomThumbUpdate {
            item_id: id,
            old_path,
            new_path,
            palettes,
            undo_before: None,
            undo_after: None,
        })
    }

    /// `<data_dir>/uploads/`, where Import writes Suzaku's own copies (never the Eagle library).
    pub fn uploads_dir(&self) -> PathBuf {
        self.layout.uploads_dir()
    }

    /// A standalone window, or one switched away from the server's library,
    /// still needs snapshots. While the server owns this schedule the fallback
    /// only checks a local lock. Closing or switching wakes the worker at once.
    #[cfg(not(test))]
    fn snapshot_fallback(
        layout: &phoenix_db::layout::Layout,
    ) -> Option<std::sync::mpsc::Sender<()>> {
        use phoenix_db::layout::{SNAPSHOT_CHECK_INTERVAL, SnapshotSchedule};
        if !layout.portable || layout.db_in_library {
            return None;
        }
        let layout = layout.clone();
        let (stop, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("suzaku-snapshot-fallback".into())
            .spawn(move || {
                let mut delay = std::time::Duration::from_secs(120);
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(delay) {
                    delay = SNAPSHOT_CHECK_INTERVAL;
                    let result = SnapshotSchedule::claim(&layout)
                        .and_then(|owner| owner.map(|schedule| schedule.run_if_due()).transpose());
                    if let Err(error) = result {
                        eprintln!("suzaku: could not update the library snapshot: {error}");
                    }
                }
            })
            .ok()?;
        Some(stop)
    }

    /// Standalone desktop scheduled-backup fallback timer: runs while Suzaku Desktop is open and
    /// deduplicates cleanly against `suzakud` via the shared `.suzaku-backup.lock` and cadence
    /// check. Disconnecting the channel wakes and exits the worker on close or library switch.
    #[cfg(not(test))]
    fn backup_fallback(layout: &phoenix_db::layout::Layout) -> Option<std::sync::mpsc::Sender<()>> {
        use phoenix_db::layout::{BACKUP_CHECK_INTERVAL, DESKTOP_SETTINGS_FILE};
        let user_dir = Self::user_dir()?;
        let settings_path = user_dir.join(DESKTOP_SETTINGS_FILE);
        let db_path = layout.db_path.clone();
        let (stop, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("suzaku-backup-fallback".into())
            .spawn(move || {
                let mut delay = std::time::Duration::from_secs(120);
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(delay) {
                    delay = BACKUP_CHECK_INTERVAL;
                    if let Err(error) = crate::backup_ui::run_desktop_backup_fallback_tick(
                        &db_path,
                        &settings_path,
                        &user_dir,
                        phoenix_core::now_ms(),
                    ) {
                        eprintln!("suzaku: scheduled library backup failed: {error}");
                    }
                }
            })
            .ok()?;
        Some(stop)
    }

    /// The gate that serializes Eagle passes over this database (the Eagle write-back holds it
    /// while it writes).
    pub(crate) fn eagle_sync_gate_handle(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.eagle_sync_gate)
    }

    /// The library's data folder (`<library>/suzaku/` once migrated; the database's directory
    /// before): uploads, indexes, exports, the database snapshot.
    pub fn data_dir(&self) -> &Path {
        &self.layout.data_dir
    }

    // ── Non-destructive mutations (write ONLY to Phoenix's SQLite DB) ───────────────────────

    pub fn set_rating(&self, id: ItemId, rating: u8) -> phoenix_core::Result<()> {
        self.batch_set_rating(&[id], rating)
    }

    pub fn set_favourite(&self, id: ItemId, fav: bool) -> phoenix_core::Result<()> {
        self.batch_set_favourite(&[id], fav)
    }

    pub fn set_seen(&self, id: ItemId, seen: bool) -> phoenix_core::Result<()> {
        self.batch_set_seen(&[id], seen)
    }

    pub fn set_name(&self, id: ItemId, name: &str) -> phoenix_core::Result<()> {
        self.set_names_batch(&[(id, name.to_owned())])
    }

    pub fn set_annotation(&self, id: ItemId, note: Option<&str>) -> phoenix_core::Result<()> {
        self.set_annotations_batch(&[(id, note.map(str::to_owned))])
    }

    /// Writes one comment of item `item` (`None` deletes it). Marks the item's comments as
    /// Suzaku's and queues it for Sync to Eagle.
    pub fn set_comment(
        &self,
        item: ItemId,
        comment_id: &str,
        value: Option<&phoenix_core::ItemComment>,
    ) -> phoenix_core::Result<()> {
        let mut db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        // The row, its tombstone, the edit bit and the Eagle queue change together.
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        match value {
            Some(comment) => {
                // The comments panel checked a new edit; Undo and Redo put back what was there.
                phoenix_db::comments::restore_comment(&tx, comment)?;
            }
            None => {
                phoenix_db::comments::delete_comment(&tx, item, comment_id)?;
            }
        }
        tx.commit().map_err(storage_err)
    }

    /// The comments of one item, in order.
    pub fn comments(&self, item: ItemId) -> phoenix_core::Result<Vec<phoenix_core::ItemComment>> {
        let db = self.aux();
        phoenix_db::comments::list_comments(db.conn(), item)
    }

    pub fn set_url(&self, id: ItemId, url: Option<&str>) -> phoenix_core::Result<()> {
        self.set_urls_batch(&[(id, url.map(str::to_owned))])
    }

    pub fn move_to_trash(&self, id: ItemId, now_ms: i64) -> phoenix_core::Result<()> {
        self.batch_move_to_trash(&[id], now_ms)
    }

    pub fn add_tag(&self, id: ItemId, tag_name: &str, now_ms: i64) -> phoenix_core::Result<TagId> {
        let mut db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let tag_id = find_or_insert_tag_preserving_group(db.conn(), tag_name)?;
        {
            let tx = db.conn_mut().transaction().map_err(storage_err)?;
            tx.execute(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 VALUES (?1, ?2, 0, 'user', ?3)
                 ON CONFLICT(item_id, tag_id) DO UPDATE SET suggested = 0, updated_at_ms = excluded.updated_at_ms",
                params![id.0, tag_id.0, now_ms],
            )
            .map_err(storage_err)?;
            tx.execute(
                "UPDATE items SET modified_at_ms = ?1 WHERE id = ?2",
                params![phoenix_db::items::next_item_stamp(&tx, now_ms)?, id.0],
            )
            .map_err(storage_err)?;
            tx.commit().map_err(storage_err)?;
        }
        let _ = db.sync_item_tags_text(id);
        Ok(tag_id)
    }

    pub fn remove_tag(&self, id: ItemId, tag_id: TagId) -> phoenix_core::Result<()> {
        let mut db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        {
            let tx = db.conn_mut().transaction().map_err(storage_err)?;
            tx.execute(
                "DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                params![id.0, tag_id.0],
            )
            .map_err(storage_err)?;
            tx.execute(
                "UPDATE items SET modified_at_ms = ?1 WHERE id = ?2",
                params![phoenix_db::items::next_item_stamp(&tx, now_ms())?, id.0],
            )
            .map_err(storage_err)?;
            tx.commit().map_err(storage_err)?;
        }
        let _ = db.sync_item_tags_text(id);
        Ok(())
    }

    /// Top tags with item counts for the Eagle-style All Tags browser (confirmed assignments
    /// only, the same counts as [`Self::tag_stats`]).
    ///
    /// With a fresh catalog the counts are the sizes of its per-tag bitmaps and only the tag
    /// names are read from SQLite (one 12k-row scan); the `GROUP BY` over every `item_tags` row
    /// (about 250 ms at 1.5M items) is the fallback for a cold or stale catalog. Both paths
    /// order the same way: count descending, then the Unicode-lowercased name, then the id.
    pub fn top_tags(&self, limit: usize) -> Vec<(TagId, String, String, u32)> {
        let from_catalog = self.with_fresh_catalog(|cat| {
            cat.by_tag
                .iter()
                .map(|(id, bm)| (*id, bm.len() as u32))
                .filter(|&(_, n)| n > 0)
                .collect::<HashMap<TagId, u32>>()
        });
        let db = self.aux();
        let mut out: Vec<(TagId, String, String, u32)> = Vec::new();
        match from_catalog {
            Some(counts) => {
                if let Ok(mut stmt) = db.conn().prepare(
                    "SELECT t.id, t.name, COALESCE(g.name, 'General')
                     FROM tags t LEFT JOIN tag_groups g ON g.id = t.group_id",
                ) && let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        TagId(r.get::<_, u32>(0)?),
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                }) {
                    out.extend(rows.flatten().filter_map(|(id, name, group)| {
                        counts.get(&id).map(|&n| (id, name, group, n))
                    }));
                }
            }
            None => {
                if let Ok(mut stmt) = db.conn().prepare(
                    "SELECT t.id, t.name, COALESCE(g.name, 'General'), COUNT(it.item_id)
                     FROM tags t
                     LEFT JOIN tag_groups g ON g.id = t.group_id
                     JOIN item_tags it ON it.tag_id = t.id AND it.suggested = 0
                     GROUP BY t.id",
                ) && let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        TagId(r.get::<_, u32>(0)?),
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, u32>(3)?,
                    ))
                }) {
                    out.extend(rows.flatten());
                }
            }
        }
        out.sort_by_cached_key(|(id, name, _, n)| {
            (std::cmp::Reverse(*n), name.to_lowercase(), id.0)
        });
        out.truncate(limit);
        out
    }

    /// The first `limit` ids of `query` from the catalog alone: `None` when the catalog is cold
    /// or stale, or when the query needs SQLite (manual folder order, full-text search, URL /
    /// note text). The freshness check and the query happen under one read of the catalog, so
    /// there is no gap in which it could go stale between them.
    pub(crate) fn catalog_first_page_ids(
        &self,
        query: &LiveQuery,
        limit: usize,
    ) -> Option<Vec<u32>> {
        if crate::fast_catalog::needs_sql_manual_order(query)
            || query.extra.needs_worker()
            || Self::unresolved_text_hits(query)
            || crate::fast_catalog::search_free_text(&query.search)
                .trim()
                .chars()
                .count()
                >= 3
        {
            return None;
        }
        self.with_fresh_catalog(|cat| cat.query_first_page_ids(query, None, limit))
    }

    /// Folders that directly hold at least one item that is not in the trash, from the fresh
    /// catalog (`None` while it is cold or stale).
    pub(crate) fn random_folder_candidates(&self) -> Option<Vec<FolderId>> {
        self.with_fresh_catalog(|cat| {
            let mut ids: Vec<FolderId> = cat
                .by_folder_direct
                .iter()
                .filter(|(_, bm)| !bm.is_disjoint(&cat.active))
                .map(|(id, _)| *id)
                .collect();
            ids.sort_unstable();
            ids
        })
    }

    /// A random live (not trashed) photo of the library, picked from the warm in-memory catalog
    /// alone: a handful of random slots are tried first (photos are most of a library), then the
    /// photo ∩ live bitmaps are indexed. Never touches SQLite; `None` while the catalog is cold
    /// or the library holds no photo.
    pub(crate) fn random_live_image(
        &self,
        seed: u64,
        excluded_folders: &[FolderId],
    ) -> Option<ItemId> {
        self.with_fresh_catalog(|cat| cat.random_live_image(seed, excluded_folders))
            .flatten()
    }

    /// Warms the first screen of each of `queries` so the first click finds the thumbnails
    /// resolved and decoding under way: the ids come from the catalog alone (never a SQLite
    /// scan), their rows are hydrated by primary key (which resolves and remembers the
    /// thumbnail paths) and the top tiles are queued at the low end of the decode queue.
    /// A query that needs SQLite (manual folder order) or whose rows cannot be read is
    /// skipped, and the run then ends [`Prewarm::Skipped`], not `Done`. Stops at the first
    /// query that finds the catalog not fresh, so the caller never records a warm-up that did
    /// not happen. Call off the UI thread.
    pub(crate) fn prewarm_queries(
        &self,
        queries: &[LiveQuery],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Prewarm {
        /// Items hydrated per query, and how many of them get a tile queued.
        const PAGE: usize = 48;
        const TILES: usize = 24;
        let waker: rune::Waker = Arc::new(|| {});
        let mut skipped = false;
        for query in queries {
            if cancelled() {
                return Prewarm::Cancelled;
            }
            if crate::fast_catalog::needs_sql_manual_order(query) {
                skipped = true;
                continue;
            }
            let Some(ids) = self.catalog_first_page_ids(query, PAGE) else {
                return Prewarm::Stale;
            };
            let Ok(hydrated) = self.hydrate_ids_cancellable(&ids, cancelled) else {
                if cancelled() {
                    return Prewarm::Cancelled;
                }
                skipped = true;
                continue;
            };
            for item in hydrated.items.iter().flatten().take(TILES) {
                if let Some((path, _)) = hydrated.media_paths.get(&item.id) {
                    let _ = crate::assets::load_tile_background(path, Some(Arc::clone(&waker)));
                }
            }
            // Gentle on the disk and the decode threads: a click always goes first.
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        if skipped {
            Prewarm::Skipped
        } else {
            Prewarm::Done
        }
    }

    /// Item counts of every tag plus the tag-group colours, for the Quick Switcher. Reads the
    /// in-memory catalog bitmaps when warm, else one `GROUP BY` over `item_tags`; call it off
    /// the UI thread.
    pub fn tag_stats(&self, rev: u64) -> crate::quick_switcher::TagStats {
        // Read before the counts: a write landing meanwhile makes the stats look stale (and
        // refreshed) rather than hide it.
        let dv = self.current_data_version();
        let from_catalog = self.with_fresh_catalog(|cat| {
            cat.by_tag
                .iter()
                .map(|(id, bm)| (*id, bm.len() as u32))
                .collect::<HashMap<TagId, u32>>()
        });
        let cold = from_catalog.is_none();
        let counts = from_catalog.unwrap_or_else(|| self.tag_counts_from_sql());
        crate::quick_switcher::TagStats {
            counts,
            group_colors: self.tag_group_colors(),
            rev,
            dv,
            cold,
        }
    }

    /// Whether `stats` still describe the database: same tag revision, no write since, and
    /// (for counts read before the catalog was warm) still cold-only.
    pub fn tag_stats_are_current(&self, stats: &crate::quick_switcher::TagStats, rev: u64) -> bool {
        stats.rev == rev
            && stats.dv == self.current_data_version()
            && !(stats.cold && self.is_catalog_ready())
    }

    /// Per-tag item counts straight from SQLite, confirmed assignments only (the catalog's
    /// `by_tag` does not hold suggested AI tags, so cold and warm counts agree). Uses its own
    /// read-only connection: the shared read connection is never held for the whole scan.
    pub(crate) fn tag_counts_from_sql(&self) -> HashMap<TagId, u32> {
        let mut counts = HashMap::new();
        let Ok(conn) = open_read_only(&self.db_path) else {
            return counts;
        };
        if let Ok(mut stmt) = conn
            .prepare("SELECT tag_id, COUNT(*) FROM item_tags WHERE suggested = 0 GROUP BY tag_id")
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok((TagId(r.get::<_, u32>(0)?), r.get::<_, u32>(1)?))
            })
        {
            counts.extend(rows.flatten());
        }
        counts
    }

    /// Recursive active item counts per tag (including descendant tags), respecting locked
    /// `excluded_folders`. Uses the warm `FastCatalog` bitmaps when ready; on a cold catalog,
    /// computes flat counts for all tags in one `GROUP BY` and runs `COUNT(DISTINCT ...)` over a
    /// cycle-safe recursive CTE only for tags that actually have children (`parent_id` targets).
    pub fn tag_recursive_counts(&self, excluded_folders: &[FolderId]) -> HashMap<TagId, u32> {
        if let Some(counts) =
            self.with_fresh_catalog(|cat| cat.recursive_tag_counts(excluded_folders))
        {
            return counts;
        }
        let mut counts = HashMap::new();
        let Ok(conn) = open_read_only(&self.db_path) else {
            return counts;
        };
        let excluded_json = if excluded_folders.is_empty() {
            None
        } else {
            let ids: Vec<u32> = excluded_folders.iter().map(|f| f.0).collect();
            serde_json::to_string(&ids).ok()
        };

        // Pass 1: exact direct active counts for every tag (already final for all leaf tags).
        let flat_sql = if excluded_json.is_some() {
            "WITH RECURSIVE locked(id) AS (
                 SELECT id FROM folders WHERE id IN (SELECT value FROM json_each(?1))
                 UNION
                 SELECT f.id FROM folders f JOIN locked l ON f.parent_id = l.id
             )
             SELECT it.tag_id, COUNT(*)
             FROM item_tags it
             JOIN items i ON i.id = it.item_id AND i.trashed_at_ms IS NULL
             WHERE it.suggested = 0
               AND NOT EXISTS (
                   SELECT 1 FROM item_folders ifo
                   WHERE ifo.item_id = i.id AND ifo.folder_id IN (SELECT id FROM locked)
               )
             GROUP BY it.tag_id"
        } else {
            "SELECT it.tag_id, COUNT(*)
             FROM item_tags it
             JOIN items i ON i.id = it.item_id AND i.trashed_at_ms IS NULL
             WHERE it.suggested = 0
             GROUP BY it.tag_id"
        };
        let _ = if let Some(ref json) = excluded_json {
            conn.prepare(flat_sql).and_then(|mut stmt| {
                let rows = stmt.query_map([json], |r| {
                    Ok((TagId(r.get::<_, u32>(0)?), r.get::<_, u32>(1)?))
                })?;
                counts.extend(rows.flatten());
                Ok(())
            })
        } else {
            conn.prepare(flat_sql).and_then(|mut stmt| {
                let rows = stmt.query_map([], |r| {
                    Ok((TagId(r.get::<_, u32>(0)?), r.get::<_, u32>(1)?))
                })?;
                counts.extend(rows.flatten());
                Ok(())
            })
        };

        // Pass 2: skip recursive work altogether when the library has no parent-child tags.
        let has_parents: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tags WHERE parent_id IS NOT NULL)",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !has_parents {
            return counts;
        }

        // Only parent tags (targets of `tags.parent_id`) need distinct subtree counts.
        let parent_sql = if excluded_json.is_some() {
            "WITH RECURSIVE
                 locked(id) AS (
                     SELECT id FROM folders WHERE id IN (SELECT value FROM json_each(?1))
                     UNION
                     SELECT f.id FROM folders f JOIN locked l ON f.parent_id = l.id
                 ),
                 sub(root_id, tag_id) AS (
                     SELECT DISTINCT parent_id, parent_id FROM tags WHERE parent_id IS NOT NULL
                     UNION
                     SELECT s.root_id, t.id FROM sub s JOIN tags t ON t.parent_id = s.tag_id
                 )
             SELECT s.root_id, COUNT(DISTINCT it.item_id)
             FROM sub s
             JOIN item_tags it ON it.tag_id = s.tag_id AND it.suggested = 0
             JOIN items i ON i.id = it.item_id AND i.trashed_at_ms IS NULL
             WHERE NOT EXISTS (
                 SELECT 1 FROM item_folders ifo
                 WHERE ifo.item_id = i.id AND ifo.folder_id IN (SELECT id FROM locked)
             )
             GROUP BY s.root_id"
        } else {
            "WITH RECURSIVE
                 sub(root_id, tag_id) AS (
                     SELECT DISTINCT parent_id, parent_id FROM tags WHERE parent_id IS NOT NULL
                     UNION
                     SELECT s.root_id, t.id FROM sub s JOIN tags t ON t.parent_id = s.tag_id
                 )
             SELECT s.root_id, COUNT(DISTINCT it.item_id)
             FROM sub s
             JOIN item_tags it ON it.tag_id = s.tag_id AND it.suggested = 0
             JOIN items i ON i.id = it.item_id AND i.trashed_at_ms IS NULL
             GROUP BY s.root_id"
        };
        let _ = if let Some(ref json) = excluded_json {
            conn.prepare(parent_sql).and_then(|mut stmt| {
                let rows = stmt.query_map([json], |r| {
                    Ok((TagId(r.get::<_, u32>(0)?), r.get::<_, u32>(1)?))
                })?;
                counts.extend(rows.flatten());
                Ok(())
            })
        } else {
            conn.prepare(parent_sql).and_then(|mut stmt| {
                let rows = stmt.query_map([], |r| {
                    Ok((TagId(r.get::<_, u32>(0)?), r.get::<_, u32>(1)?))
                })?;
                counts.extend(rows.flatten());
                Ok(())
            })
        };
        counts
    }

    /// Returns a random folder that has items (for the `Random set` action).
    pub fn random_folder_with_items(&self, exclude: Option<FolderId>) -> Option<FolderId> {
        let db = self.aux();
        let exclude_id = exclude.map(|f| f.0).unwrap_or(0);
        db.conn()
            .query_row(
                "SELECT folder_id FROM item_folders WHERE folder_id != ?1 ORDER BY RANDOM() LIMIT 1",
                [exclude_id],
                |r| r.get::<_, u32>(0),
            )
            .ok()
            .map(FolderId)
    }

    /// Bounded-latency synchronous query for the UI thread: returns `Some` ONLY when
    /// `FastCatalog` is warm, no FTS5 / per-folder manual order is needed, AND either the query
    /// is cached (every smart view, any size: one `Arc::clone`) or it matches
    /// `<= MAX_SYNC_ITEMS` items. The id lookup of a fresh snapshot is sorted off-thread.
    pub fn try_fast_snapshot_sync(&self, query: &LiveQuery) -> Option<Arc<QuerySnapshot>> {
        if crate::fast_catalog::needs_sql_manual_order(query)
            || query.extra.needs_worker()
            || Self::unresolved_text_hits(query)
            || crate::fast_catalog::search_free_text(&query.search)
                .trim()
                .chars()
                .count()
                >= 3
        {
            return None;
        }
        self.with_fresh_catalog_nonblocking(|cat| {
            cat.try_query_snapshot_sync(query, MAX_SYNC_ITEMS)
        })
        .flatten()
    }

    /// Pure in-RAM lookup of already-resolved thumbnail paths (`ItemId -> (PathBuf, 0)`) loaded
    /// from `thumb_paths.idx` or earlier hydration — zero SQLite, zero disk I/O.
    pub fn cached_thumb_paths(&self, ids: &[u32]) -> HashMap<ItemId, (PathBuf, u8)> {
        let thumbs = self
            .resolved_thumbs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out = HashMap::new();
        for &id in ids {
            let item_id = ItemId(id);
            if let Some(p) = thumbs.get(&item_id) {
                out.insert(item_id, (p.clone(), 0));
            }
        }
        out
    }

    /// Removes cached folder covers referencing any item in `ids` (e.g. after trashing/deleting).
    pub(crate) fn invalidate_folder_covers_for_items(&self, ids: &[ItemId]) {
        if ids.is_empty() {
            return;
        }
        let id_set: HashSet<ItemId> = ids.iter().copied().collect();
        let mut map = self
            .resolved_folder_covers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.retain(|_, (item_id, _)| !id_set.contains(item_id));
    }

    /// Removes cached folder covers for `folders` and their ancestors (after membership edits).
    pub(crate) fn invalidate_folder_covers(&self, folders: &[FolderId]) {
        if folders.is_empty() {
            return;
        }
        let mut to_drop: HashSet<FolderId> = HashSet::new();
        let fnames = self.folder_names.lock().unwrap_or_else(|e| e.into_inner());
        for &fid in folders {
            let mut cur = Some(fid);
            while let Some(id) = cur {
                if !to_drop.insert(id) {
                    break;
                }
                cur = fnames.get(&id).and_then(|(_, parent, _)| *parent);
            }
        }
        drop(fnames);
        let mut map = self
            .resolved_folder_covers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for fid in to_drop {
            map.remove(&fid);
        }
    }

    /// Clears all cached folder covers (used after structural tree edits like folder deletion/reparent).
    pub(crate) fn invalidate_all_folder_covers(&self) {
        self.resolved_folder_covers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Pure in-RAM lookup of valid, already-resolved folder cover paths (`FolderId -> PathBuf`),
    /// with ZERO disk writes on the UI thread:
    /// 1. Checks `resolved_folder_covers` and validates each entry against `FastCatalog` (when
    ///    warm) AND `assets::is_tile_backed_off` so trashed, moved, or deleted covers are dropped
    ///    and re-resolved instead of sticking forever.
    /// 2. For misses when `FastCatalog` is warm, accepts ONLY the top (#1) candidate if its
    ///    thumbnail path is already in `resolved_thumbs` (never skipping pinned/earlier items).
    pub fn cached_folder_covers(&self, ids: &[FolderId]) -> HashMap<FolderId, PathBuf> {
        self.cached_folder_covers_excluding(ids, &[])
    }

    /// Same as [`Self::cached_folder_covers`], skipping `excluded_folders` and rejecting any
    /// cached cover whose item belongs to a folder in `excluded_folders`.
    pub fn cached_folder_covers_excluding(
        &self,
        ids: &[FolderId],
        excluded_folders: &[FolderId],
    ) -> HashMap<FolderId, PathBuf> {
        let mut out = HashMap::new();
        let mut stale_fids = Vec::new();
        let mut remaining = Vec::new();
        let snapshot_entries: Vec<(FolderId, Option<(ItemId, PathBuf)>)> = {
            let cached = self
                .resolved_folder_covers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            ids.iter()
                .filter(|fid| !excluded_folders.contains(fid))
                .map(|&fid| (fid, cached.get(&fid).cloned()))
                .collect()
        };
        let validated: Vec<(FolderId, Option<(ItemId, PathBuf)>)> = if let Some(v) = self
            .with_fresh_catalog_nonblocking(|cat| {
                snapshot_entries
                    .iter()
                    .map(|(fid, entry)| match entry {
                        Some((iid, path))
                            if cat.is_cover_item_valid_excluding(*fid, *iid, excluded_folders)
                                && !crate::assets::is_tile_backed_off(path) =>
                        {
                            (*fid, Some((*iid, path.clone())))
                        }
                        Some(_) => (*fid, None),
                        None => (*fid, None),
                    })
                    .collect::<Vec<_>>()
            }) {
            for ((fid, orig), (_, valid)) in snapshot_entries.iter().zip(v.iter()) {
                // Only evict from the persisted cache when no lock filter rejected a valid cover.
                if excluded_folders.is_empty() && orig.is_some() && valid.is_none() {
                    stale_fids.push(*fid);
                }
            }
            v
        } else if !excluded_folders.is_empty() {
            // Catalog is cold and locked folders exist: do not trust unverified persisted cover
            // entries without proving the cover item lies outside every locked folder.
            snapshot_entries
                .into_iter()
                .map(|(fid, _)| (fid, None))
                .collect()
        } else {
            snapshot_entries
                .into_iter()
                .map(|(fid, entry)| match entry {
                    Some((iid, path)) if !crate::assets::is_tile_backed_off(&path) => {
                        (fid, Some((iid, path)))
                    }
                    Some(_) => {
                        stale_fids.push(fid);
                        (fid, None)
                    }
                    None => (fid, None),
                })
                .collect()
        };
        if !stale_fids.is_empty() {
            let mut cached = self
                .resolved_folder_covers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for fid in stale_fids {
                cached.remove(&fid);
            }
        }
        for (fid, entry) in validated {
            if let Some((_, path)) = entry {
                out.insert(fid, path);
            } else {
                remaining.push(fid);
            }
        }
        if remaining.is_empty() {
            return out;
        }
        // Zero-I/O shortcut: ONLY accept candidate #0 (the authoritative pinned/first cover)
        // when its thumbnail path is already in RAM — never skip earlier items or write to disk
        // on the UI thread.
        if let Some(top_cands) = self.with_fresh_catalog_nonblocking(|cat| {
            remaining
                .iter()
                .filter_map(|&fid| {
                    cat.cover_candidate_ids_excluding(fid, 1, excluded_folders)
                        .into_iter()
                        .next()
                        .map(|cid| (fid, ItemId(cid)))
                })
                .collect::<Vec<_>>()
        }) {
            let thumbs = self
                .resolved_thumbs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (fid, cid) in top_cands {
                if let Some(p) = thumbs.get(&cid)
                    && !crate::assets::is_tile_backed_off(p)
                {
                    out.insert(fid, p.clone());
                }
            }
        }
        out
    }

    fn record_folder_covers(&self, entries: &[(FolderId, ItemId, PathBuf)]) {
        if entries.is_empty() {
            return;
        }
        let mut newly_discovered = Vec::new();
        {
            let mut map = self
                .resolved_folder_covers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (fid, iid, path) in entries {
                let entry = (*iid, path.clone());
                if map.get(fid) != Some(&entry) {
                    map.insert(*fid, entry);
                    newly_discovered.push((*fid, *iid, path.clone()));
                }
            }
        }
        if !newly_discovered.is_empty()
            && let Some(ref fc_path) = self.folder_cover_index_path
        {
            crate::fast_tile_cache::append_folder_covers(fc_path, &newly_discovered);
        }
    }

    /// Resolves covers for many folders (non-cancellable convenience wrapper for tests/headless).
    pub fn folder_covers_batch(&self, ids: &[FolderId]) -> HashMap<FolderId, PathBuf> {
        self.folder_covers_batch_cancellable_excluding(ids, &[], &|| false)
    }

    /// Resolves covers for many folders, never traversing `excluded_folders` or picking items in
    /// `excluded_folders`.
    pub fn folder_covers_batch_excluding(
        &self,
        ids: &[FolderId],
        excluded_folders: &[FolderId],
    ) -> HashMap<FolderId, PathBuf> {
        self.folder_covers_batch_cancellable_excluding(ids, excluded_folders, &|| false)
    }

    /// Cancellable high-speed cover resolver:
    /// 1. Validated hits from `resolved_folder_covers` (loaded from NVMe `folder_covers.idx`).
    /// 2. When `FastCatalog` is warm: O(1) in-RAM BFS cover candidates matching SQL order, ONE
    ///    batched `SELECT ... WHERE id IN (...)` on `hydrate_conns`, and cancellable `rayon`
    ///    parallel disk probes (aborts immediately between items if the user switched folders!).
    /// 3. Fallback (initial startup warmup): `hydrate_conns` BFS + cancellable `rayon` probes.
    pub fn folder_covers_batch_cancellable(
        &self,
        ids: &[FolderId],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> HashMap<FolderId, PathBuf> {
        self.folder_covers_batch_cancellable_excluding(ids, &[], cancelled)
    }

    /// Cancellable cover resolver excluding locked folders and any items inside them.
    pub fn folder_covers_batch_cancellable_excluding(
        &self,
        ids: &[FolderId],
        excluded_folders: &[FolderId],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> HashMap<FolderId, PathBuf> {
        let mut seen = HashSet::new();
        let wanted: Vec<FolderId> = ids
            .iter()
            .copied()
            .filter(|id| !excluded_folders.contains(id) && seen.insert(*id))
            .collect();
        if wanted.is_empty() || cancelled() {
            return HashMap::new();
        }
        let mut out = self.cached_folder_covers_excluding(&wanted, excluded_folders);
        let missing: Vec<FolderId> = wanted
            .into_iter()
            .filter(|fid| !out.contains_key(fid))
            .collect();
        if missing.is_empty() || cancelled() {
            return out;
        }
        let persist_covers = excluded_folders.is_empty() && {
            let db = self.aux();
            matches!(
                phoenix_db::folders::all_protected_folder_ids_in_conn(db.conn()),
                Ok(ids) if ids.is_empty()
            )
        };
        out.extend(self.resolve_uncached_folder_covers(
            &missing,
            excluded_folders,
            persist_covers,
            cancelled,
        ));
        out
    }

    /// Re-resolves covers for `ids` bypassing the read-only `cached_folder_covers` shortcut,
    /// persisting newly resolved non-locked covers to `resolved_folder_covers` +
    /// `folder_covers.idx` and removing stale entries for folders that no longer have a cover.
    pub(crate) fn refresh_folder_covers_and_persist(&self, ids: &[FolderId]) {
        let mut seen = HashSet::new();
        let wanted: Vec<FolderId> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        if wanted.is_empty() {
            return;
        }
        {
            let mut cached = self
                .resolved_folder_covers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for fid in &wanted {
                cached.remove(fid);
            }
        }
        let protected: Vec<FolderId> = {
            let db = self.aux();
            match phoenix_db::folders::all_protected_folder_ids_in_conn(db.conn()) {
                Ok(ids) => ids.into_iter().collect(),
                Err(_) => {
                    // Fail closed on storage error: do not persist any cover entries.
                    return;
                }
            }
        };
        let public_wanted: Vec<FolderId> = wanted
            .iter()
            .copied()
            .filter(|fid| !protected.contains(fid))
            .collect();
        let resolved = if public_wanted.is_empty() {
            HashMap::new()
        } else {
            self.resolve_uncached_folder_covers(&public_wanted, &protected, true, &|| false)
        };
        let cleared: Vec<FolderId> = wanted
            .into_iter()
            .filter(|fid| !resolved.contains_key(fid))
            .collect();
        if !cleared.is_empty()
            && let Some(ref fc_path) = self.folder_cover_index_path
        {
            crate::fast_tile_cache::remove_folder_covers(fc_path, &cleared);
        }
    }

    fn resolve_uncached_folder_covers(
        &self,
        missing: &[FolderId],
        excluded_folders: &[FolderId],
        persist_covers: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> HashMap<FolderId, PathBuf> {
        let mut out = HashMap::new();
        if missing.is_empty() || cancelled() {
            return out;
        }

        // Fast path: in-memory FastCatalog + ONE batched SQL query + cancellable rayon probes.
        if let Some(folder_cands) = self.with_fresh_catalog(|cat| {
            missing
                .iter()
                .map(|&fid| {
                    (
                        fid,
                        cat.cover_candidate_ids_excluding(fid, 4, excluded_folders),
                    )
                })
                .collect::<Vec<_>>()
        }) {
            let mut unique_ids: Vec<u32> = Vec::new();
            let mut id_set: HashSet<u32> = HashSet::new();
            for (_, cands) in &folder_cands {
                for &cid in cands {
                    if id_set.insert(cid) {
                        unique_ids.push(cid);
                    }
                }
            }
            let mut file_hints: HashMap<u32, ItemFileHint> =
                HashMap::with_capacity(unique_ids.len());
            for chunk in unique_ids.chunks(500) {
                if cancelled() {
                    return out;
                }
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT id, eagle_id, name, ext FROM items WHERE id IN ({placeholders})"
                );
                let slot =
                    self.hydrate_rr.fetch_add(1, Ordering::Relaxed) % self.hydrate_conns.len();
                let conn = self.hydrate_conns[slot]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Ok(mut stmt) = conn.prepare(&sql)
                    && let Ok(rows) =
                        stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                            Ok((
                                r.get::<_, u32>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        })
                {
                    for (id, eagle_id, name, ext) in rows.flatten() {
                        file_hints.insert(id, (eagle_id, name, ext));
                    }
                }
            }
            let resolved_pairs: Vec<(FolderId, Option<(ItemId, PathBuf)>)> = folder_cands
                .par_iter()
                .map(|(fid, cands)| {
                    if cancelled() {
                        return (*fid, None);
                    }
                    let hit = cands.iter().find_map(|&cid| {
                        if cancelled() {
                            return None;
                        }
                        let (eagle_id, name, ext) = file_hints.get(&cid)?;
                        let p = self.resolve_thumb_on_disk(eagle_id, name, ext)?;
                        Some((ItemId(cid), p))
                    });
                    (*fid, hit)
                })
                .collect();
            let mut new_thumbs = Vec::new();
            let mut new_covers = Vec::new();
            for (fid, hit) in resolved_pairs {
                if let Some((item_id, p)) = hit {
                    new_thumbs.push((item_id, p.clone()));
                    new_covers.push((fid, item_id, p.clone()));
                    out.insert(fid, p);
                }
            }
            if !new_thumbs.is_empty() {
                if let Some(ref idx_path) = self.thumb_index_path {
                    crate::fast_tile_cache::append_thumb_paths(idx_path, &new_thumbs);
                }
                let mut thumbs = self
                    .resolved_thumbs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for (id, p) in new_thumbs {
                    thumbs.insert(id, p);
                }
            }
            if persist_covers {
                self.record_folder_covers(&new_covers);
            }
            return out;
        }

        // Fallback (first ~1s while FastCatalog warms): use a `hydrate_conns` slot + cancellable
        // rayon parallel disk probes across CPU cores.
        let mut rows: Vec<(FolderId, Vec<CoverCandidateRow>)> = Vec::with_capacity(missing.len());
        for &fid in missing {
            if cancelled() {
                return out;
            }
            let slot = self.hydrate_rr.fetch_add(1, Ordering::Relaxed) % self.hydrate_conns.len();
            let conn = self.hydrate_conns[slot]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            rows.push((fid, find_cover_rows_excluding(&conn, fid, excluded_folders)));
        }
        let resolved_pairs: Vec<(FolderId, Option<(ItemId, PathBuf)>)> = rows
            .par_iter()
            .map(|(fid, candidates)| {
                if cancelled() {
                    return (*fid, None);
                }
                let hit = candidates.iter().find_map(|(cid, eagle_id, name, ext)| {
                    if cancelled() {
                        return None;
                    }
                    let p = self.resolve_thumb_on_disk(eagle_id, name, ext)?;
                    Some((ItemId(*cid), p))
                });
                (*fid, hit)
            })
            .collect();
        let mut new_covers = Vec::new();
        for (fid, hit) in resolved_pairs {
            if let Some((iid, p)) = hit {
                new_covers.push((fid, iid, p.clone()));
                out.insert(fid, p);
            }
        }
        if persist_covers {
            self.record_folder_covers(&new_covers);
        }
        out
    }

    /// Resolves up to `limit` preview thumbnail paths for hovering/scrubbing `folder_id` (and its
    /// non-excluded descendants), strictly excluding any items belonging to `excluded_folders`.
    /// Intended to be called off the UI thread by [`crate::folder_scrub::FolderScrubHub`].
    pub fn folder_scrub_preview_paths_excluding(
        &self,
        folder_id: FolderId,
        excluded_folders: &[FolderId],
        limit: usize,
    ) -> Vec<PathBuf> {
        if limit == 0 || excluded_folders.contains(&folder_id) {
            return Vec::new();
        }
        let cand_limit = limit.saturating_mul(2).max(limit);
        let mut hints: Vec<(u32, String, String, String)> = Vec::new();

        if let Some(cands) = self.with_fresh_catalog(|cat| {
            cat.cover_candidate_ids_excluding_per_folder(
                folder_id,
                cand_limit,
                cand_limit,
                excluded_folders,
            )
        }) {
            if !cands.is_empty() {
                let mut by_id: HashMap<u32, ItemFileHint> = HashMap::with_capacity(cands.len());
                for chunk in cands.chunks(500) {
                    let placeholders = vec!["?"; chunk.len()].join(", ");
                    let sql = format!(
                        "SELECT id, eagle_id, name, ext FROM items WHERE id IN ({placeholders})"
                    );
                    let slot =
                        self.hydrate_rr.fetch_add(1, Ordering::Relaxed) % self.hydrate_conns.len();
                    let conn = self.hydrate_conns[slot]
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Ok(mut stmt) = conn.prepare(&sql)
                        && let Ok(rows) =
                            stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                                Ok((
                                    r.get::<_, u32>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, String>(3)?,
                                ))
                            })
                    {
                        for (id, eagle_id, name, ext) in rows.flatten() {
                            by_id.insert(id, (eagle_id, name, ext));
                        }
                    }
                }
                for cid in cands {
                    if let Some((eagle_id, name, ext)) = by_id.remove(&cid) {
                        hints.push((cid, eagle_id, name, ext));
                    }
                }
            }
        } else {
            let slot = self.hydrate_rr.fetch_add(1, Ordering::Relaxed) % self.hydrate_conns.len();
            let conn = self.hydrate_conns[slot]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            hints = find_cover_rows_excluding_limit(&conn, folder_id, excluded_folders, cand_limit);
        }

        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(limit);
        for (_, eagle_id, name, ext) in hints {
            if out.len() >= limit {
                break;
            }
            if let Some(p) = self.resolve_thumb_on_disk(&eagle_id, &name, &ext)
                && seen.insert(p.clone())
            {
                out.push(p);
            }
        }
        out
    }
}

/// Sorted IDs of every password-protected folder and all of its descendants.
fn all_protected_folder_ids(folders: &[Folder]) -> Vec<FolderId> {
    let mut direct_protected = HashSet::new();
    let mut id_set = HashSet::with_capacity(folders.len());
    for f in folders {
        id_set.insert(f.id);
        if f.is_password_protected() {
            direct_protected.insert(f.id);
        }
    }
    if direct_protected.is_empty() {
        return Vec::new();
    }
    let parents: HashMap<FolderId, Option<FolderId>> = folders
        .iter()
        .map(|f| (f.id, f.parent_id.filter(|pid| id_set.contains(pid))))
        .collect();
    let chains = phoenix_core::folder_lock::build_protected_chains(&parents, &direct_protected);
    let mut out: Vec<FolderId> = chains.keys().copied().collect();
    out.sort_unstable_by_key(|f| f.0);
    out
}

/// The per-user directory the layout resolves against (none under test, so a test never reads
/// or writes the real machine's `storage.json`).
fn user_dir_for_layout() -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        phoenix_db::layout::user_dir()
    }
}

// ── Folder management, duplicates, filters, smart folders, batch edits ────────────────────

/// Smart folders live in `schema_meta` under this key as a JSON array (shared with the CLI
/// adopter, which imports Eagle smart folders into the same list).
pub const SMART_FOLDERS_META_KEY: &str = phoenix_eagle::smart_folders::PRESETS_META_KEY;

/// See [`LiveLibrary::load_smart_folder_notes`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SmartFolderNotes {
    /// Imported preset id → the Eagle rules its import dropped, one per line.
    pub per_preset: std::collections::HashMap<String, String>,
    /// One line per Eagle smart folder that could not be imported.
    pub skipped: Vec<String>,
    /// Eagle smart folders imported as presets.
    pub imported: usize,
    /// Rules dropped across the imported presets.
    pub dropped_rules: usize,
}

pub(crate) fn storage_err(e: impl std::fmt::Display) -> phoenix_core::PhoenixError {
    phoenix_core::PhoenixError::Storage(e.to_string())
}

impl LiveLibrary {
    /// Creates a folder in Phoenix's SQLite database only; nothing is written to the Eagle
    /// `.library` on disk. New folders sort after their siblings.
    pub fn create_folder(
        &self,
        name: &str,
        parent_id: Option<FolderId>,
    ) -> phoenix_core::Result<Folder> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let folder = Self::insert_folder(&tx, name, parent_id)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.remember_folder(&folder);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.add_folder(folder.id, folder.parent_id, &folder.name)
        });
        Ok(folder)
    }

    fn remember_folder(&self, folder: &Folder) {
        self.folder_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(folder.id, (folder.name.clone(), folder.parent_id, 0));
    }

    fn insert_folder(
        conn: &rusqlite::Connection,
        name: &str,
        parent_id: Option<FolderId>,
    ) -> phoenix_core::Result<Folder> {
        phoenix_db::manage::create_folder_in_tx(conn, name, parent_id)
    }

    /// Renames a folder in Phoenix's database only.
    pub fn rename_folder(&self, id: FolderId, new_name: &str) -> phoenix_core::Result<()> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        phoenix_db::manage::rename_folder(&tx, id, new_name)?;
        // A name change can reorder equal-sort siblings in folder covers.
        let parent = tx
            .query_row("SELECT parent_id FROM folders WHERE id=?1", [id.0], |r| {
                r.get::<_, Option<u32>>(0)
            })
            .map_err(storage_err)?
            .map(FolderId);
        let siblings = ordered_siblings(&tx, parent)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        let trimmed = new_name.trim();
        self.with_catalog_mut(pre_dv, |cat| cat.rename_folder(id, trimmed, siblings));
        if let Some(parent) = parent {
            self.invalidate_folder_covers(&[parent]);
        }
        if let Some(entry) = self
            .folder_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&id)
        {
            entry.0 = new_name.trim().to_string();
        }
        Ok(())
    }

    /// Pins or unpins a folder in Phoenix's database only.
    pub fn toggle_folder_pinned(&self, id: FolderId, pinned: bool) -> phoenix_core::Result<()> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        tx.execute(
            "UPDATE folders SET pinned = ?1 WHERE id = ?2",
            params![i64::from(pinned), id.0],
        )
        .map_err(storage_err)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        // Pinning changes sidebar order only.
        self.restamp_catalog_or_rebuild(pre_dv);
        Ok(())
    }

    /// Adds items to a folder (an item may live in many folders). Already-present items are kept
    /// where they are; new ones are appended after the current last position.
    pub fn add_items_to_folder(
        &self,
        item_ids: &[ItemId],
        folder_id: FolderId,
    ) -> phoenix_core::Result<()> {
        if item_ids.is_empty() {
            return Ok(());
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let exists: bool = tx
            .query_row("SELECT 1 FROM folders WHERE id = ?1", [folder_id.0], |_| {
                Ok(true)
            })
            .unwrap_or(false);
        if !exists {
            return Err(storage_err("folder does not exist"));
        }
        let mut position: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM item_folders WHERE folder_id = ?1",
                [folder_id.0],
                |r| r.get(0),
            )
            .map_err(storage_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO item_folders (item_id, folder_id, position)
                     SELECT id, ?2, ?3 FROM items WHERE id = ?1",
                )
                .map_err(storage_err)?;
            for id in item_ids {
                let added = stmt
                    .execute(params![id.0, folder_id.0, position])
                    .map_err(storage_err)?;
                position += added as i64;
            }
        }
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        bump_items_modified(&tx, item_ids, stamp)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.invalidate_folder_covers(&[folder_id]);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.add_to_folder(item_ids, folder_id);
            cat.touch_modified(item_ids, stamp);
        });
        Ok(())
    }

    /// Removes items from one folder (they stay in the library and in their other folders).
    pub fn remove_items_from_folder(
        &self,
        item_ids: &[ItemId],
        folder_id: FolderId,
    ) -> phoenix_core::Result<()> {
        if item_ids.is_empty() {
            return Ok(());
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        {
            let mut stmt = tx
                .prepare("DELETE FROM item_folders WHERE item_id = ?1 AND folder_id = ?2")
                .map_err(storage_err)?;
            for id in item_ids {
                stmt.execute(params![id.0, folder_id.0])
                    .map_err(storage_err)?;
            }
        }
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        bump_items_modified(&tx, item_ids, stamp)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.invalidate_folder_covers(&[folder_id]);
        self.invalidate_folder_covers_for_items(item_ids);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.remove_from_folder(item_ids, folder_id);
            cat.touch_modified(item_ids, stamp);
        });
        Ok(())
    }

    /// Reorders `moved_ids` within `folder_id` immediately before `before_id`.
    pub fn reorder_folder_items(
        &self,
        folder_id: FolderId,
        moved_ids: &[ItemId],
        before_id: ItemId,
    ) -> phoenix_core::Result<bool> {
        Ok(self
            .reorder_folder_items_at(folder_id, moved_ids, before_id, FolderDropSide::Before)?
            .is_some())
    }

    /// Reorders `moved_ids` within `folder_id` before or after `target_id`, updating only rows
    /// whose `item_folders.position` actually changed and returning the reversible diff.
    pub fn reorder_folder_items_at(
        &self,
        folder_id: FolderId,
        moved_ids: &[ItemId],
        target_id: ItemId,
        side: FolderDropSide,
    ) -> phoenix_core::Result<Option<FolderReorderDiff>> {
        if moved_ids.is_empty() || moved_ids.contains(&target_id) {
            return Ok(None);
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let current: Vec<(ItemId, i64)> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT item_id, position FROM item_folders
                     WHERE folder_id = ?1
                     ORDER BY position ASC, item_id ASC",
                )
                .map_err(storage_err)?;
            let rows = stmt
                .query_map([folder_id.0], |r| {
                    Ok((ItemId(r.get::<_, u32>(0)?), r.get::<_, i64>(1)?))
                })
                .map_err(storage_err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(storage_err)?
        };
        let current_ids: Vec<ItemId> = current.iter().map(|(id, _)| *id).collect();
        let Some(reordered) = compute_reordered_ids_at(&current_ids, moved_ids, target_id, side)
        else {
            return Ok(None);
        };
        let diff = compute_minimal_position_updates(&current, &reordered);
        if diff.after.is_empty() {
            return Ok(None);
        }
        {
            let mut stmt = tx
                .prepare_cached(
                    "UPDATE item_folders SET position = ?1 WHERE folder_id = ?2 AND item_id = ?3",
                )
                .map_err(storage_err)?;
            for &(id, pos) in &diff.after {
                stmt.execute(params![pos, folder_id.0, id.0])
                    .map_err(storage_err)?;
            }
        }
        let touched: Vec<ItemId> = diff.after.iter().map(|(id, _)| *id).collect();
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        bump_items_modified(&tx, &touched, stamp)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.invalidate_folder_covers(&[folder_id]);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.touch_modified(&touched, stamp);
        });
        Ok(Some(diff))
    }

    /// Restores or applies explicit `(item_id, position)` pairs in `folder_id` (used by Undo/Redo).
    pub fn set_folder_item_positions(
        &self,
        folder_id: FolderId,
        positions: &[(ItemId, i64)],
    ) -> phoenix_core::Result<()> {
        if positions.is_empty() {
            return Ok(());
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "UPDATE item_folders SET position = ?1 WHERE folder_id = ?2 AND item_id = ?3",
                )
                .map_err(storage_err)?;
            for &(id, pos) in positions {
                stmt.execute(params![pos, folder_id.0, id.0])
                    .map_err(storage_err)?;
            }
        }
        let touched: Vec<ItemId> = positions.iter().map(|(id, _)| *id).collect();
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        bump_items_modified(&tx, &touched, stamp)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.invalidate_folder_covers(&[folder_id]);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.touch_modified(&touched, stamp);
        });
        Ok(())
    }

    // ── Duplicates ──────────────────────────────────────────────────────────────────────────

    /// Confirmed tags on `ids` with how many of them carry each, most common first: from the
    /// warm catalog's tag bitmaps, otherwise one grouped query per 500 ids on the persistent
    /// `aux_conn`. Runs off the UI thread (see `inspector::multi_selection_tags`).
    pub fn tag_counts_of_items(&self, ids: &[ItemId]) -> Vec<(TagId, u32)> {
        if ids.is_empty() {
            return Vec::new();
        }
        if let Some(counts) = self.with_fresh_catalog(|cat| cat.confirmed_tag_counts(ids)) {
            return counts;
        }
        let db = self.aux();
        query_tag_counts(db.conn(), ids).unwrap_or_default()
    }

    /// Finds up to `limit` groups of duplicate items: exact `blake3_hash` matches first, then
    /// items sharing `(size_bytes, width, height, ext)` with `size_bytes > 0` (a "likely
    /// duplicate" heuristic for libraries whose hashes are not populated yet).
    pub fn find_duplicate_groups(&self, limit: usize) -> Vec<DuplicateGroup> {
        self.find_duplicate_groups_excluding(limit, &[])
    }

    /// Finds up to `limit` groups of duplicate items outside `excluded_folders` on a dedicated
    /// read-only WAL connection so scans never contend with `aux_conn`. Groups left with fewer
    /// than two unlocked members are dropped.
    pub fn find_duplicate_groups_excluding(
        &self,
        limit: usize,
        excluded_folders: &[FolderId],
    ) -> Vec<DuplicateGroup> {
        if limit == 0 {
            return Vec::new();
        }
        let Ok(conn) = open_read_only(&self.db_path) else {
            return Vec::new();
        };
        let locked_json = (!excluded_folders.is_empty()).then(|| {
            let ids: Vec<u32> = excluded_folders.iter().map(|f| f.0).collect();
            serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string())
        });
        let mut groups: Vec<(DuplicateReason, Vec<DuplicateRow>)> = Vec::new();
        {
            // 1. Exact content hash.
            let hashes: Vec<Vec<u8>> = if let Some(ref json) = locked_json {
                conn.prepare(
                    "SELECT blake3_hash FROM items INDEXED BY idx_items_active_blake3
                     WHERE trashed_at_ms IS NULL AND blake3_hash IS NOT NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM item_folders lif
                           WHERE lif.item_id = items.id
                             AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
                       )
                     GROUP BY blake3_hash HAVING COUNT(*) >= 2
                     ORDER BY COUNT(*) DESC
                     LIMIT ?1",
                )
                .and_then(|mut stmt| {
                    stmt.query_map(params![limit as i64, json], |r| r.get::<_, Vec<u8>>(0))
                        .map(|rows| rows.flatten().collect())
                })
                .unwrap_or_default()
            } else {
                conn.prepare(
                    "SELECT blake3_hash FROM items INDEXED BY idx_items_active_blake3
                     WHERE trashed_at_ms IS NULL AND blake3_hash IS NOT NULL
                     GROUP BY blake3_hash HAVING COUNT(*) >= 2
                     ORDER BY COUNT(*) DESC
                     LIMIT ?1",
                )
                .and_then(|mut stmt| {
                    stmt.query_map([limit as i64], |r| r.get::<_, Vec<u8>>(0))
                        .map(|rows| rows.flatten().collect())
                })
                .unwrap_or_default()
            };
            for hash in hashes {
                let members = if let Some(ref json) = locked_json {
                    member_rows(
                        &conn,
                        HASH_MEMBERS_EXCLUDING,
                        &[&hash as &dyn rusqlite::ToSql, json],
                    )
                } else {
                    member_rows(&conn, HASH_MEMBERS, &[&hash as &dyn rusqlite::ToSql])
                };
                if members.len() >= 2 {
                    groups.push((DuplicateReason::ExactHash, members));
                }
            }

            // 2. Same size + dimensions + extension.
            let remaining = limit.saturating_sub(groups.len());
            if remaining > 0 {
                let keys: Vec<(i64, i64, i64, String)> = if let Some(ref json) = locked_json {
                    conn.prepare(
                        "SELECT size_bytes, width, height, LOWER(ext) FROM items INDEXED BY idx_items_active_dup
                         WHERE trashed_at_ms IS NULL AND size_bytes > 0
                           AND NOT EXISTS (
                               SELECT 1 FROM item_folders lif
                               WHERE lif.item_id = items.id
                                 AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
                           )
                         GROUP BY size_bytes, width, height, LOWER(ext)
                         HAVING COUNT(*) >= 2
                         ORDER BY COUNT(*) DESC, size_bytes DESC
                         LIMIT ?1",
                    )
                    .and_then(|mut stmt| {
                        stmt.query_map(params![(remaining + groups.len()) as i64, json], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                        })
                        .map(|rows| rows.flatten().collect())
                    })
                    .unwrap_or_default()
                } else {
                    conn.prepare(
                        "SELECT size_bytes, width, height, LOWER(ext) FROM items INDEXED BY idx_items_active_dup
                         WHERE trashed_at_ms IS NULL AND size_bytes > 0
                         GROUP BY size_bytes, width, height, LOWER(ext)
                         HAVING COUNT(*) >= 2
                         ORDER BY COUNT(*) DESC, size_bytes DESC
                         LIMIT ?1",
                    )
                    .and_then(|mut stmt| {
                        stmt.query_map([(remaining + groups.len()) as i64], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                        })
                        .map(|rows| rows.flatten().collect())
                    })
                    .unwrap_or_default()
                };
                for (size, w, h, ext) in keys {
                    if groups.len() >= limit {
                        break;
                    }
                    let members = if let Some(ref json) = locked_json {
                        member_rows(&conn, SIZE_MEMBERS_EXCLUDING, &[&size, &w, &h, &ext, json])
                    } else {
                        member_rows(&conn, SIZE_MEMBERS, &[&size, &w, &h, &ext])
                    };
                    if members.len() >= 2 {
                        groups.push((DuplicateReason::SameSizeAndDimensions, members));
                    }
                }
            }
        }
        drop(conn);

        groups
            .into_iter()
            .map(|(reason, rows)| {
                let members: Vec<DuplicateMember> = rows
                    .into_iter()
                    .map(|row| self.duplicate_member(row))
                    .collect();
                let key = members
                    .iter()
                    .map(|m| m.id.0.to_string())
                    .collect::<Vec<_>>()
                    .join("-");
                DuplicateGroup {
                    key,
                    reason,
                    members,
                }
            })
            .collect()
    }

    /// Finds up to `limit` groups of visually similar images: active items whose stored
    /// perceptual hashes (`items.phash`, written on ingest and by the background backfill) lie
    /// within `max_distance` Hamming bits, clustered as connected components by the shared MIH
    /// engine ([`phoenix_media::hash::cluster_near_duplicates`]). Exact copies share a hash, so
    /// they are found too. Biggest groups come first; inside a group the largest version (most
    /// pixels, then most bytes) comes first, so "keep first" keeps the best copy. Images without
    /// a hash yet are not considered (see [`Self::count_unhashed_images`]).
    pub fn find_similar_groups(&self, max_distance: u32, limit: usize) -> Vec<DuplicateGroup> {
        self.find_similar_groups_excluding(max_distance, limit, &[])
    }

    /// Same as [`Self::find_similar_groups`], excluding items in `excluded_folders` and running
    /// on a dedicated read-only WAL connection so scans never block `aux_conn`.
    pub fn find_similar_groups_excluding(
        &self,
        max_distance: u32,
        limit: usize,
        excluded_folders: &[FolderId],
    ) -> Vec<DuplicateGroup> {
        use phoenix_media::hash::{MihIndex, cluster_near_duplicates};
        if limit == 0 {
            return Vec::new();
        }
        let Ok(conn) = open_read_only(&self.db_path) else {
            return Vec::new();
        };
        let mut locked_key = excluded_folders.to_vec();
        locked_key.sort_unstable_by_key(|f| f.0);
        locked_key.dedup();
        let locked_json = (!locked_key.is_empty()).then(|| {
            let ids: Vec<u32> = locked_key.iter().map(|f| f.0).collect();
            serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string())
        });
        let cache_key = (
            self.current_data_version(),
            self.bookkeeping_commits.load(Ordering::Acquire),
            locked_key,
        );
        let index = {
            let guard = self
                .phash_mih_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .filter(|(key, _)| *key == cache_key)
                .map(|(_, idx)| Arc::clone(idx))
        };
        let index = match index {
            Some(idx) => idx,
            None => {
                let mut built = MihIndex::default();
                let rows: Vec<(u32, i64)> = if let Some(ref json) = locked_json {
                    conn.prepare(
                        "SELECT id, phash FROM items
                         WHERE trashed_at_ms IS NULL AND phash IS NOT NULL
                           AND kind IN ('image', 'animated_image')
                           AND NOT EXISTS (
                               SELECT 1 FROM item_folders lif
                               WHERE lif.item_id = items.id
                                 AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?1))
                           )",
                    )
                    .and_then(|mut stmt| {
                        stmt.query_map([json], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?)))
                            .map(|rows| rows.flatten().collect::<Vec<_>>())
                    })
                    .unwrap_or_default()
                } else {
                    conn.prepare(
                        "SELECT id, phash FROM items
                         WHERE trashed_at_ms IS NULL AND phash IS NOT NULL
                           AND kind IN ('image', 'animated_image')",
                    )
                    .and_then(|mut stmt| {
                        stmt.query_map([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?)))
                            .map(|rows| rows.flatten().collect::<Vec<_>>())
                    })
                    .unwrap_or_default()
                };
                for (id, hash) in rows {
                    built.insert(ItemId(id), hash as u64);
                }
                let arc = Arc::new(built);
                *self
                    .phash_mih_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some((cache_key, Arc::clone(&arc)));
                arc
            }
        };
        let mut clusters = cluster_near_duplicates(&index, max_distance);
        drop(index);
        clusters.sort_by(|a, b| {
            b.members
                .len()
                .cmp(&a.members.len())
                .then(a.representative.cmp(&b.representative))
        });
        clusters.truncate(limit);
        if clusters.is_empty() {
            return Vec::new();
        }

        // Batch-fetch metadata for all cluster members in chunked IN queries instead of one
        // SQLite query per cluster, then release the connection before disk lookups.
        let mut all_ids: Vec<u32> = Vec::new();
        for cluster in &clusters {
            all_ids.push(cluster.representative.0);
            all_ids.extend(cluster.members.iter().map(|(id, _)| id.0));
        }
        all_ids.sort_unstable();
        all_ids.dedup();

        let mut by_id: HashMap<u32, DuplicateRow> = HashMap::with_capacity(all_ids.len());
        {
            for chunk in all_ids.chunks(500) {
                let marks = vec!["?"; chunk.len()].join(",");
                let sql = if locked_json.is_some() {
                    format!(
                        "SELECT id, eagle_id, name, ext, size_bytes, width, height, created_at_ms
                         FROM items
                         WHERE trashed_at_ms IS NULL AND id IN ({marks})
                           AND NOT EXISTS (
                               SELECT 1 FROM item_folders lif
                               WHERE lif.item_id = items.id
                                 AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?))
                           )"
                    )
                } else {
                    format!(
                        "SELECT id, eagle_id, name, ext, size_bytes, width, height, created_at_ms
                         FROM items WHERE trashed_at_ms IS NULL AND id IN ({marks})"
                    )
                };
                let Ok(mut stmt) = conn.prepare(&sql) else {
                    continue;
                };
                let mut sql_params: Vec<&dyn rusqlite::ToSql> =
                    Vec::with_capacity(chunk.len() + usize::from(locked_json.is_some()));
                for id in chunk {
                    sql_params.push(id);
                }
                if let Some(ref json) = locked_json {
                    sql_params.push(json);
                }
                let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(sql_params), |r| {
                    Ok((
                        r.get::<_, u32>(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                }) else {
                    continue;
                };
                for row in rows.flatten() {
                    by_id.insert(row.0, row);
                }
            }
        }
        drop(conn);

        let mut groups = Vec::with_capacity(clusters.len());
        for cluster in clusters {
            let mut rows: Vec<DuplicateRow> = std::iter::once(cluster.representative.0)
                .chain(cluster.members.iter().map(|(id, _)| id.0))
                .filter_map(|id| by_id.get(&id).cloned())
                .collect();
            if rows.len() < 2 {
                continue;
            }
            rows.sort_by(|a, b| {
                let area_a = a.5.saturating_mul(a.6);
                let area_b = b.5.saturating_mul(b.6);
                area_b
                    .cmp(&area_a)
                    .then_with(|| b.4.cmp(&a.4))
                    .then_with(|| a.0.cmp(&b.0))
            });
            rows.truncate(SIMILAR_GROUP_MEMBER_CAP);
            let members: Vec<DuplicateMember> = rows
                .into_iter()
                .map(|row| self.duplicate_member(row))
                .collect();
            let key = members
                .iter()
                .map(|m| m.id.0.to_string())
                .collect::<Vec<_>>()
                .join("-");
            groups.push(DuplicateGroup {
                key,
                reason: DuplicateReason::Similar,
                members,
            });
        }
        groups
    }

    fn duplicate_member(&self, row: DuplicateRow) -> DuplicateMember {
        let (id, eagle_id, name, ext, size, width, height, created_at_ms) = row;
        let (thumb_path, original_path) = self
            .info_dir(&eagle_id)
            .map(|dir| duplicate_paths(&dir, &name, &ext))
            .unwrap_or_default();
        DuplicateMember {
            id: ItemId(id),
            thumb_path,
            original_path,
            name,
            ext,
            size_bytes: size.max(0) as u64,
            width: width.max(0) as u32,
            height: height.max(0) as u32,
            created_at_ms,
        }
    }

    // ── Filters ─────────────────────────────────────────────────────────────────────────────

    /// File extensions present in the (non-trashed) library with item counts, most common first,
    /// for the filter bar's Types picker.
    pub fn list_extensions(&self) -> Vec<(String, u32)> {
        self.list_extensions_excluding(&[])
    }

    /// File extensions present among active items outside `excluded_folders`.
    pub fn list_extensions_excluding(&self, excluded_folders: &[FolderId]) -> Vec<(String, u32)> {
        if let Some(exts) =
            self.with_fresh_catalog(|cat| cat.list_extensions_excluding(excluded_folders))
        {
            return exts;
        }
        let db = self.aux();
        if excluded_folders.is_empty() {
            return db
                .conn()
                .prepare(
                    "SELECT LOWER(ext), COUNT(*) AS c FROM items
                     WHERE trashed_at_ms IS NULL AND ext != ''
                     GROUP BY LOWER(ext) ORDER BY c DESC, LOWER(ext) ASC",
                )
                .and_then(|mut stmt| {
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))
                        .map(|rows| rows.flatten().collect())
                })
                .unwrap_or_default();
        }
        let locked_ids: Vec<u32> = excluded_folders.iter().map(|f| f.0).collect();
        let Ok(locked_json) = serde_json::to_string(&locked_ids) else {
            return Vec::new();
        };
        db.conn()
            .prepare(
                "SELECT LOWER(ext), COUNT(*) AS c FROM items
                 WHERE trashed_at_ms IS NULL AND ext != ''
                   AND NOT EXISTS (
                       SELECT 1 FROM item_folders lif
                       WHERE lif.item_id = items.id
                         AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?1))
                   )
                 GROUP BY LOWER(ext) ORDER BY c DESC, LOWER(ext) ASC",
            )
            .and_then(|mut stmt| {
                stmt.query_map([locked_json], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default()
    }

    // ── Smart folders ───────────────────────────────────────────────────────────────────────

    /// Loads persisted smart folders. Returns `None` when none were ever saved (so callers keep
    /// their built-in presets) and `Some(vec)` (possibly empty) once the user saved a list.
    pub fn load_smart_folders(&self) -> Option<Vec<SmartFolderPreset>> {
        let db = self.aux();
        let raw: String = db
            .conn()
            .query_row(
                "SELECT value FROM schema_meta WHERE key = ?1",
                [SMART_FOLDERS_META_KEY],
                |r| r.get(0),
            )
            .ok()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let arr = value.as_array()?;
        Some(
            arr.iter()
                .filter_map(SmartFolderPreset::from_json)
                .collect(),
        )
    }

    /// What the Eagle smart-folder import left behind: per imported preset id, the rules it
    /// could not translate (one per line, for the row tooltip; presets without dropped rules
    /// are left out), and one line per Eagle folder it could not import at all.
    pub fn load_smart_folder_notes(&self) -> SmartFolderNotes {
        let db = self.aux();
        let mut notes = SmartFolderNotes::default();
        for (eagle_id, entry) in phoenix_eagle::smart_folders::read_imported(db.conn()) {
            if !entry.imported {
                let reasons: Vec<String> = entry.issues.iter().map(|i| i.to_string()).collect();
                notes.skipped.push(if reasons.is_empty() {
                    entry.name.clone()
                } else {
                    reasons.join("; ")
                });
                continue;
            }
            notes.imported += 1;
            if entry.issues.is_empty() {
                continue;
            }
            notes.dropped_rules += entry.issues.len();
            let lines: Vec<String> = entry
                .issues
                .iter()
                .map(|i| {
                    if i.rule.is_empty() {
                        i.reason.clone()
                    } else {
                        format!("{} ({})", i.rule, i.reason)
                    }
                })
                .collect();
            notes.per_preset.insert(
                phoenix_eagle::smart_folders::preset_id_for(&eagle_id),
                lines.join("\n"),
            );
        }
        notes
    }

    /// Persists the smart folder list as JSON in `schema_meta`.
    pub fn save_smart_folders(&self, presets: &[SmartFolderPreset]) -> phoenix_core::Result<()> {
        let json = serde_json::Value::Array(presets.iter().map(|p| p.to_json()).collect());
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        db.conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![SMART_FOLDERS_META_KEY, json.to_string()],
            )
            .map_err(storage_err)?;
        Ok(())
    }
}

/// Platform classification reported by `phoenixd` for a paired mobile device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PairedDevicePlatform {
    Ios,
    Android,
    Desktop,
    #[default]
    Other,
}

impl PairedDevicePlatform {
    pub fn from_api_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ios" => Self::Ios,
            "android" => Self::Android,
            "desktop" => Self::Desktop,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ios => "iOS",
            Self::Android => "Android",
            Self::Desktop => "Desktop",
            Self::Other => "Mobile",
        }
    }
}

/// One paired mobile device returned by the local `phoenixd` daemon (never carries secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedDeviceInfo {
    pub id: String,
    pub name: String,
    pub platform: PairedDevicePlatform,
    pub user_agent: Option<String>,
    pub remote_addr: Option<String>,
    pub paired_at_ms: i64,
    pub last_seen_ms: i64,
}

/// Full pairing state returned by the local `phoenixd` daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonPairingInfo {
    pub daemon_reachable: bool,
    pub lan_enabled: bool,
    pub pairing_uri: Option<String>,
    pub urls: Vec<String>,
    pub error: Option<String>,
    /// How many tools the daemon's MCP server lists (`tools/list`). Only the background status
    /// probe asks, so `None` also means "not asked" for explicit pairing replies.
    pub mcp_tool_count: Option<usize>,
    /// Paired mobile devices reported by the daemon (`None` when omitted by an older daemon or
    /// error reply).
    pub paired_devices: Option<Vec<PairedDeviceInfo>>,
}

fn daemon_data_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = TEST_DAEMON_DATA_DIR.with(|d| d.borrow().clone()) {
        return dir;
    }
    LiveLibrary::user_dir()
}

#[cfg(test)]
thread_local! {
    /// Test seam for local daemon requests (`fetch_local_daemon_*` / `revoke_local_daemon_*`).
    static TEST_DAEMON_DATA_DIR: std::cell::RefCell<Option<Option<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// Overrides the data directory used by local daemon HTTP helpers on this test thread.
/// Passing `None` forces `daemon_data_dir()` to return `None` (skipping loopback I/O).
#[cfg(test)]
pub(crate) fn set_test_daemon_data_dir(dir: Option<PathBuf>) {
    TEST_DAEMON_DATA_DIR.with(|d| *d.borrow_mut() = Some(dir));
}

/// Clears any test override set by [`set_test_daemon_data_dir`].
#[cfg(test)]
pub(crate) fn clear_test_daemon_data_dir() {
    TEST_DAEMON_DATA_DIR.with(|d| *d.borrow_mut() = None);
}

/// Fetches the local daemon's mobile pairing state (`GET /api/server/pairing`), running fresh
/// address discovery (including Tailscale).
pub fn fetch_local_daemon_pairing_info() -> DaemonPairingInfo {
    let Some(data_dir) = daemon_data_dir() else {
        return DaemonPairingInfo::default();
    };
    request_daemon_pairing(&data_dir, PairingRequest::Fresh)
}

/// Lightweight status probe for background tray polling (`GET /api/server/pairing?cached=1`):
/// skips external `tailscale` subprocesses so polling stays fast and cheap.
/// Also counts the tools the daemon's MCP server really lists, so Settings never shows a guess.
pub fn fetch_local_daemon_status() -> DaemonPairingInfo {
    let Some(data_dir) = daemon_data_dir() else {
        return DaemonPairingInfo::default();
    };
    let mut info = request_daemon_pairing(&data_dir, PairingRequest::Cached);
    if info.daemon_reachable {
        info.mcp_tool_count = request_mcp_tool_count(&data_dir);
    }
    info
}

/// Lists paired mobile devices from the local `phoenixd` daemon (`GET /api/server/devices`).
pub fn fetch_local_daemon_paired_devices() -> Result<Vec<PairedDeviceInfo>, String> {
    let Some(data_dir) = daemon_data_dir() else {
        return Err("Could not locate Suzaku data directory.".to_string());
    };
    fetch_daemon_paired_devices_from(&data_dir)
}

/// Lists paired mobile devices from the daemon configured under `data_dir`.
pub fn fetch_daemon_paired_devices_from(data_dir: &Path) -> Result<Vec<PairedDeviceInfo>, String> {
    use phoenix_protocol::loopback::{LoopbackError, LoopbackRequest, send_request};
    use std::time::Duration;

    let (port, token) = daemon_endpoint(data_dir);
    let resp = send_request(LoopbackRequest {
        port,
        method: "GET",
        path: "/api/server/devices",
        token: token.as_deref(),
        body: None,
        connect_timeout: Duration::from_millis(800),
        read_timeout: Duration::from_secs(2),
        write_timeout: Duration::from_secs(2),
        max_response_bytes: 128 * 1024,
    })
    .map_err(|err| match err {
        LoopbackError::Unreachable(_) => "Suzaku Server (suzakud) is not running.".to_string(),
        LoopbackError::Transport(_) => "Could not send request to Suzaku Server.".to_string(),
        LoopbackError::InvalidResponse(_) => "Invalid response from Suzaku Server.".to_string(),
    })?;
    if resp.status != 200 {
        return Err(format!(
            "Suzaku Server rejected the paired devices request (HTTP {}).",
            resp.status
        ));
    }
    parse_paired_devices_response(&String::from_utf8_lossy(&resp.body))
}

/// Revokes a paired mobile device on the local `phoenixd` daemon (`POST /api/server/devices/revoke`)
/// and returns the updated list of remaining paired devices.
pub fn revoke_local_daemon_paired_device(id: &str) -> Result<Vec<PairedDeviceInfo>, String> {
    let Some(data_dir) = daemon_data_dir() else {
        return Err("Could not locate Suzaku data directory.".to_string());
    };
    revoke_daemon_paired_device_from(&data_dir, id)
}

/// Revokes a paired mobile device against the daemon configured under `data_dir`.
pub fn revoke_daemon_paired_device_from(
    data_dir: &Path,
    id: &str,
) -> Result<Vec<PairedDeviceInfo>, String> {
    use phoenix_protocol::loopback::{LoopbackError, LoopbackRequest, send_request};
    use std::time::Duration;

    let (port, token) = daemon_endpoint(data_dir);
    let payload = serde_json::json!({ "id": id }).to_string();
    let resp = send_request(LoopbackRequest {
        port,
        method: "POST",
        path: "/api/server/devices/revoke",
        token: token.as_deref(),
        body: Some(payload.as_bytes()),
        connect_timeout: Duration::from_millis(800),
        read_timeout: Duration::from_secs(3),
        write_timeout: Duration::from_secs(2),
        max_response_bytes: 128 * 1024,
    })
    .map_err(|err| match err {
        LoopbackError::Unreachable(_) => "Suzaku Server (suzakud) is not running.".to_string(),
        LoopbackError::Transport(_) => "Could not send request to Suzaku Server.".to_string(),
        LoopbackError::InvalidResponse(_) => "Invalid response from Suzaku Server.".to_string(),
    })?;
    if resp.status != 200 {
        return Err(format!(
            "Could not revoke paired device (HTTP {}).",
            resp.status
        ));
    }
    parse_paired_devices_response(&String::from_utf8_lossy(&resp.body))
}

/// File names of the background server binary installed beside the desktop app, newest first.
const DAEMON_BINARY_NAMES: &[&str] = if cfg!(windows) {
    &["suzakud.exe", "phoenixd.exe"]
} else {
    &["suzakud", "phoenixd"]
};

/// The background server binary installed beside `exe` (the desktop app), if any.
pub fn daemon_binary_beside(exe: &Path) -> Option<PathBuf> {
    DAEMON_BINARY_NAMES
        .iter()
        .map(|name| exe.with_file_name(name))
        .find(|p| p.is_file())
}

/// The background server binary installed beside this desktop app. Once found it is cached for
/// the process; while it is missing every call looks again, so a server installed (or restored)
/// while the app runs shows up without a restart.
pub fn local_daemon_binary() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(binary) = TEST_DAEMON_BINARY.with(|b| b.borrow().clone()) {
        return binary;
    }
    static BINARY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    if let Some(binary) = BINARY.get() {
        return Some(binary.clone());
    }
    let found = std::env::current_exe()
        .ok()
        .and_then(|exe| daemon_binary_beside(&exe))?;
    Some(BINARY.get_or_init(|| found).clone())
}

#[cfg(test)]
thread_local! {
    /// Test seam for [`local_daemon_binary`]: `Some(answer)` replaces the lookup on this thread.
    static TEST_DAEMON_BINARY: std::cell::RefCell<Option<Option<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes [`local_daemon_binary`] answer `binary` on this test thread.
#[cfg(test)]
pub(crate) fn set_test_daemon_binary(binary: Option<PathBuf>) {
    TEST_DAEMON_BINARY.with(|b| *b.borrow_mut() = Some(binary));
}

/// The execution alias registered in `scripts/windows/store/AppxManifest.xml` for Microsoft Store
/// installs. Unpackaged MCP clients invoke this alias instead of a versioned `WindowsApps` path.
pub(crate) const STORE_DAEMON_EXECUTION_ALIAS: &str = "suzakud.exe";

/// Resolves the command string that external MCP clients should launch for `daemon`.
///
/// Microsoft Store builds emit the stable `uap5:AppExecutionAlias` (`suzakud.exe`) so unpackaged
/// clients can launch the packaged server with Suzaku's package identity and keep working across
/// Store updates. Non-Store builds emit the resolved sibling binary path.
pub(crate) fn mcp_daemon_command_for(
    daemon: &Path,
    microsoft_store: bool,
) -> std::borrow::Cow<'_, str> {
    if microsoft_store {
        std::borrow::Cow::Borrowed(STORE_DAEMON_EXECUTION_ALIAS)
    } else {
        daemon.to_string_lossy()
    }
}

/// The MCP client config (`mcpServers`) that starts `daemon --mcp-stdio`. Stdio only: the stdio
/// server reads the per-run token itself and forwards to the running background server, so the
/// config keeps working across restarts without carrying a secret. `db` and `data_dir` match how
/// the desktop starts the background server. When the client starts before Suzaku (no server
/// answering), the stdio server starts that same background server itself (detached,
/// `--tray-fallback --db --data-dir`) and forwards to it; the server keeps running after the
/// client quits, and the desktop's own start-up then finds it already listening instead of a
/// locked library.
pub fn mcp_stdio_config(daemon: &Path, db: Option<&Path>, data_dir: Option<&Path>) -> String {
    mcp_stdio_config_for(daemon, db, data_dir, crate::MICROSOFT_STORE)
}

pub(crate) fn mcp_stdio_config_for(
    daemon: &Path,
    db: Option<&Path>,
    data_dir: Option<&Path>,
    microsoft_store: bool,
) -> String {
    let command = mcp_daemon_command_for(daemon, microsoft_store);
    let mut args = vec![serde_json::Value::from("--mcp-stdio")];
    if let Some(db) = db {
        args.push("--db".into());
        args.push(db.to_string_lossy().into_owned().into());
    }
    if let Some(dir) = data_dir {
        args.push("--data-dir".into());
        args.push(dir.to_string_lossy().into_owned().into());
    }
    let config = serde_json::json!({
        "mcpServers": {
            "suzaku": {
                "command": command,
                "args": args,
            }
        }
    });
    serde_json::to_string_pretty(&config).unwrap_or_default()
}

/// Asks the local daemon's MCP endpoint for its tool list (`tools/list` over `POST /mcp`, with
/// the per-run bearer token) and counts it. `None` when the server is down or answers badly.
fn request_mcp_tool_count(data_dir: &Path) -> Option<usize> {
    use phoenix_protocol::loopback::{DEFAULT_MAX_RESPONSE_BYTES, LoopbackRequest, send_request};
    use std::time::Duration;

    let (port, token) = daemon_endpoint(data_dir);
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
    let resp = send_request(LoopbackRequest {
        port,
        method: "POST",
        path: "/mcp",
        token: token.as_deref(),
        body: Some(body),
        connect_timeout: Duration::from_millis(800),
        read_timeout: Duration::from_secs(2),
        write_timeout: Duration::from_secs(2),
        max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
    })
    .ok()?;
    count_tools(&resp)
}

/// Counts `result.tools` in a loopback HTTP reply to `tools/list`; `None` unless it is a 200 with
/// a tool array.
fn count_tools(resp: &phoenix_protocol::loopback::LoopbackResponse) -> Option<usize> {
    if resp.status != 200 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&resp.body).ok()?;
    value.get("result")?.get("tools")?.as_array().map(Vec::len)
}

/// Toggles LAN access directly on the local `phoenixd` daemon (`POST /api/server/pairing`)
/// and returns the updated pairing info (URI, URLs, enabled state).
pub fn set_local_daemon_lan(enabled: bool) -> DaemonPairingInfo {
    let Some(data_dir) = daemon_data_dir() else {
        return DaemonPairingInfo {
            error: Some("Could not locate Suzaku data directory.".to_string()),
            ..DaemonPairingInfo::default()
        };
    };
    request_daemon_pairing(&data_dir, PairingRequest::SetLan(enabled))
}

#[cfg(test)]
fn fetch_daemon_pairing_from(data_dir: &Path) -> Option<String> {
    request_daemon_pairing(data_dir, PairingRequest::Fresh).pairing_uri
}

/// Reads `<data_dir>/server.json` (`port`, default 47120) and the bearer token
/// (`rpc.token`, else `mobile.token`) like the daemon writes them.
fn daemon_endpoint(data_dir: &Path) -> (u16, Option<String>) {
    (
        phoenix_protocol::loopback::read_daemon_port(data_dir),
        phoenix_protocol::loopback::read_daemon_token(data_dir),
    )
}

#[derive(Clone, Copy)]
enum PairingRequest {
    Fresh,
    Cached,
    SetLan(bool),
}

fn request_daemon_pairing(data_dir: &Path, kind: PairingRequest) -> DaemonPairingInfo {
    use phoenix_protocol::loopback::{LoopbackError, LoopbackRequest, send_request};
    use std::time::Duration;

    let (port, token) = daemon_endpoint(data_dir);
    // Fresh discovery may run two `tailscale` commands (up to 2s each); cached polls return
    // immediately without spawning subprocesses.
    let read_timeout = match kind {
        PairingRequest::Cached => Duration::from_secs(2),
        PairingRequest::Fresh | PairingRequest::SetLan(_) => Duration::from_secs(5),
    };
    let (method, path, payload) = match kind {
        PairingRequest::SetLan(enabled) => (
            "POST",
            "/api/server/pairing",
            Some(format!(r#"{{"lanEnabled":{enabled}}}"#).into_bytes()),
        ),
        PairingRequest::Fresh => ("GET", "/api/server/pairing", None),
        PairingRequest::Cached => ("GET", "/api/server/pairing?cached=1", None),
    };
    let resp = match send_request(LoopbackRequest {
        port,
        method,
        path,
        token: token.as_deref(),
        body: payload.as_deref(),
        connect_timeout: Duration::from_millis(800),
        read_timeout,
        write_timeout: Duration::from_secs(2),
        max_response_bytes: 64 * 1024,
    }) {
        Ok(resp) => resp,
        Err(LoopbackError::Unreachable(_)) => {
            return DaemonPairingInfo {
                daemon_reachable: false,
                error: Some("Suzaku Server (suzakud) is not running.".to_string()),
                ..DaemonPairingInfo::default()
            };
        }
        Err(LoopbackError::Transport(_)) => {
            return DaemonPairingInfo {
                daemon_reachable: false,
                error: Some("Could not send request to Suzaku Server.".to_string()),
                ..DaemonPairingInfo::default()
            };
        }
        Err(LoopbackError::InvalidResponse(_)) => {
            return DaemonPairingInfo {
                daemon_reachable: true,
                error: Some("Invalid response from Suzaku Server.".to_string()),
                ..DaemonPairingInfo::default()
            };
        }
    };
    if resp.status != 200 {
        return DaemonPairingInfo {
            daemon_reachable: true,
            error: Some("Suzaku Server rejected the pairing request.".to_string()),
            ..DaemonPairingInfo::default()
        };
    }
    parse_pairing_info(&String::from_utf8_lossy(&resp.body))
}

fn parse_paired_device(value: &serde_json::Value) -> Option<PairedDeviceInfo> {
    let obj = value.as_object()?;
    let id = obj.get("id")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Mobile Device")
        .to_string();
    let platform = obj
        .get("platform")
        .and_then(|v| v.as_str())
        .map(PairedDevicePlatform::from_api_str)
        .unwrap_or_default();
    let user_agent = obj
        .get("userAgent")
        .or_else(|| obj.get("user_agent"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let remote_addr = obj
        .get("remoteAddr")
        .or_else(|| obj.get("remote_addr"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let paired_at_ms = obj
        .get("pairedAtMs")
        .or_else(|| obj.get("paired_at_ms"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let last_seen_ms = obj
        .get("lastSeenMs")
        .or_else(|| obj.get("last_seen_ms"))
        .and_then(|v| v.as_i64())
        .unwrap_or(paired_at_ms);
    Some(PairedDeviceInfo {
        id: id.to_string(),
        name,
        platform,
        user_agent,
        remote_addr,
        paired_at_ms,
        last_seen_ms,
    })
}

fn parse_paired_devices_array(value: &serde_json::Value) -> Vec<PairedDeviceInfo> {
    value
        .as_array()
        .map(|arr| arr.iter().filter_map(parse_paired_device).collect())
        .unwrap_or_default()
}

fn parse_paired_devices_response(body: &str) -> Result<Vec<PairedDeviceInfo>, String> {
    let root: serde_json::Value = serde_json::from_str(body.trim())
        .map_err(|_| "Invalid paired devices payload from Suzaku Server.".to_string())?;
    let obj = root.get("data").filter(|v| v.is_object()).unwrap_or(&root);
    let arr = obj
        .get("devices")
        .or_else(|| obj.get("pairedDevices"))
        .or_else(|| obj.get("paired_devices"))
        .ok_or_else(|| "Missing `devices` field in Suzaku Server response.".to_string())?;
    Ok(parse_paired_devices_array(arr))
}

/// Parses either a JSend `{ "status": "success", "data": { ... } }` envelope or a flat JSON
/// pairing response from `phoenixd`.
fn parse_pairing_info(body: &str) -> DaemonPairingInfo {
    let body = body.trim();
    if let Ok(root) = serde_json::from_str::<serde_json::Value>(body) {
        let obj = root.get("data").filter(|v| v.is_object()).unwrap_or(&root);
        let pairing_uri = [
            "pairingUri",
            "pairing_uri",
            "uri",
            "url",
            "pairing_url",
            "link",
        ]
        .iter()
        .find_map(|key| {
            obj.get(*key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| root.as_str().filter(|s| !s.is_empty()).map(str::to_string));
        let lan_enabled = obj
            .get("lanEnabled")
            .or_else(|| obj.get("lan_enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| pairing_uri.is_some());
        let urls = obj
            .get("urls")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let paired_devices = obj
            .get("pairedDevices")
            .or_else(|| obj.get("paired_devices"))
            .map(parse_paired_devices_array);
        return DaemonPairingInfo {
            daemon_reachable: true,
            lan_enabled,
            pairing_uri,
            urls,
            error: None,
            mcp_tool_count: None,
            paired_devices,
        };
    }
    let uri =
        (body.contains("://") && !body.contains(char::is_whitespace)).then(|| body.to_string());
    DaemonPairingInfo {
        daemon_reachable: true,
        lan_enabled: uri.is_some(),
        pairing_uri: uri,
        urls: Vec::new(),
        error: None,
        mcp_tool_count: None,
        paired_devices: None,
    }
}

/// Extracts a pairing URI from a daemon response body (JSend envelope, flat JSON, or bare URI).
#[cfg(test)]
fn parse_pairing_body(body: &str) -> Option<String> {
    parse_pairing_info(body).pairing_uri
}

/// (id, eagle_id, name, ext, size_bytes, width, height, created_at_ms).
type DuplicateRow = (u32, String, String, String, i64, i64, i64, i64);

/// Most members listed per Similar group (the identical-content groups list 50 too).
const SIMILAR_GROUP_MEMBER_CAP: usize = 50;

/// Per-folder statistics produced by [`compute_folder_stats`], indexed like the input slice.
struct FolderStats {
    direct: Vec<u32>,
    recursive: Vec<u32>,
    child_count: Vec<u32>,
}

/// Iterative bottom-up fold of item counts over an arbitrary-depth folder forest in O(N):
/// leaves are folded into their parents first, so deep nesting and 54k+ folders never recurse.
/// Folders on a `parent_id` cycle keep only their direct counts. Recursive counts sum folder
/// memberships, so an item filed in two sibling subfolders counts once per folder.
fn compute_folder_stats(folders: &[Folder], direct_counts: &HashMap<u32, u32>) -> FolderStats {
    let n = folders.len();
    let index: HashMap<FolderId, usize> =
        folders.iter().enumerate().map(|(i, f)| (f.id, i)).collect();
    let parent_idx: Vec<Option<usize>> = folders
        .iter()
        .enumerate()
        .map(|(i, f)| {
            f.parent_id
                .and_then(|p| index.get(&p).copied())
                .filter(|&p| p != i)
        })
        .collect();
    let mut child_count = vec![0u32; n];
    for p in parent_idx.iter().flatten() {
        child_count[*p] += 1;
    }
    let direct: Vec<u32> = folders
        .iter()
        .map(|f| direct_counts.get(&f.id.0).copied().unwrap_or(0))
        .collect();
    let mut recursive = direct.clone();
    let mut pending = child_count.clone();
    let mut ready: Vec<usize> = (0..n).filter(|&i| pending[i] == 0).collect();
    while let Some(i) = ready.pop() {
        if let Some(p) = parent_idx[i] {
            recursive[p] = recursive[p].saturating_add(recursive[i]);
            pending[p] -= 1;
            if pending[p] == 0 {
                ready.push(p);
            }
        }
    }
    FolderStats {
        direct,
        recursive,
        child_count,
    }
}

fn direct_subfolder_ids(conn: &rusqlite::Connection, parent: Option<FolderId>) -> Vec<FolderId> {
    read_subfolder_ids(conn, parent).unwrap_or_default()
}

// Root-level siblings are not part of the catalog's cover traversal.
fn ordered_siblings(
    conn: &rusqlite::Connection,
    parent: Option<FolderId>,
) -> phoenix_core::Result<Vec<FolderId>> {
    match parent {
        None => Ok(Vec::new()),
        Some(_) => read_subfolder_ids(conn, parent).map_err(storage_err),
    }
}

fn read_subfolder_ids(
    conn: &rusqlite::Connection,
    parent: Option<FolderId>,
) -> rusqlite::Result<Vec<FolderId>> {
    conn.prepare(
        "SELECT id FROM folders WHERE parent_id IS ?1
         ORDER BY sort_order ASC, name COLLATE NOCASE ASC, id ASC",
    )
    .and_then(|mut stmt| {
        stmt.query_map([parent.map(|p| i64::from(p.0))], |r| {
            r.get::<_, u32>(0).map(FolderId)
        })
        .and_then(|rows| rows.collect())
    })
}

/// Candidate `(eagle_id, name, ext)` cover rows for `folder_id`, best first: the pinned cover and
/// first direct items, then the same for descendants found breadth-first (at most 64 folders
/// visited, 8 candidates collected). Several candidates are returned so a folder whose first item
/// has no file on disk still gets a cover from the next item or a descendant.
type CoverCandidateRow = (u32, String, String, String);

fn find_cover_rows(conn: &rusqlite::Connection, folder_id: FolderId) -> Vec<CoverCandidateRow> {
    find_cover_rows_excluding(conn, folder_id, &[])
}

fn find_cover_rows_excluding(
    conn: &rusqlite::Connection,
    folder_id: FolderId,
    excluded_folders: &[FolderId],
) -> Vec<CoverCandidateRow> {
    find_cover_rows_excluding_limit(conn, folder_id, excluded_folders, 8)
}

fn find_cover_rows_excluding_limit(
    conn: &rusqlite::Connection,
    folder_id: FolderId,
    excluded_folders: &[FolderId],
    max_candidates: usize,
) -> Vec<CoverCandidateRow> {
    const MAX_VISITED: usize = 64;
    if excluded_folders.contains(&folder_id) || max_candidates == 0 {
        return Vec::new();
    }
    let per_folder_limit = (max_candidates as i64).clamp(3, 32);
    let locked_json = (!excluded_folders.is_empty()).then(|| {
        let ids: Vec<u32> = excluded_folders.iter().map(|f| f.0).collect();
        serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string())
    });
    let mut queue = std::collections::VecDeque::from([folder_id]);
    let mut visited: HashSet<FolderId> = HashSet::new();
    let mut seen_items: HashSet<u32> = HashSet::new();
    let mut rows: Vec<CoverCandidateRow> = Vec::new();
    while let Some(fid) = queue.pop_front() {
        if excluded_folders.contains(&fid) || !visited.insert(fid) || visited.len() > MAX_VISITED {
            continue;
        }
        let pinned_row = if let Some(ref json) = locked_json {
            conn.query_row(
                "SELECT i.id, i.eagle_id, i.name, i.ext FROM folders f
                 JOIN items i ON i.id = f.cover_item_id
                 WHERE f.id = ?1 AND i.trashed_at_ms IS NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM item_folders lif
                       WHERE lif.item_id = i.id
                         AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
                   )",
                params![fid.0, json],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok()
        } else {
            conn.query_row(
                "SELECT i.id, i.eagle_id, i.name, i.ext FROM folders f
                 JOIN items i ON i.id = f.cover_item_id
                 WHERE f.id = ?1 AND i.trashed_at_ms IS NULL",
                [fid.0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok()
        };
        if let Some(row) = pinned_row
            && seen_items.insert(row.0)
        {
            rows.push(row);
        }
        if let Some(ref json) = locked_json {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT i.id, i.eagle_id, i.name, i.ext
                 FROM item_folders ifo JOIN items i ON i.id = ifo.item_id
                 WHERE ifo.folder_id = ?1 AND i.trashed_at_ms IS NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM item_folders lif
                       WHERE lif.item_id = i.id
                         AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
                   )
                 ORDER BY i.id ASC LIMIT ?3",
            ) && let Ok(found) = stmt.query_map(params![fid.0, json, per_folder_limit], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            }) {
                for row in found.flatten() {
                    if seen_items.insert(row.0) {
                        rows.push(row);
                    }
                }
            }
        } else if let Ok(mut stmt) = conn.prepare(
            "SELECT i.id, i.eagle_id, i.name, i.ext
             FROM item_folders ifo JOIN items i ON i.id = ifo.item_id
             WHERE ifo.folder_id = ?1 AND i.trashed_at_ms IS NULL
             ORDER BY i.id ASC LIMIT ?2",
        ) && let Ok(found) = stmt.query_map(params![fid.0, per_folder_limit], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        }) {
            for row in found.flatten() {
                if seen_items.insert(row.0) {
                    rows.push(row);
                }
            }
        }
        if rows.len() >= max_candidates {
            break;
        }
        for child in direct_subfolder_ids(conn, Some(fid)) {
            if !excluded_folders.contains(&child) {
                queue.push_back(child);
            }
        }
    }
    rows.truncate(max_candidates);
    rows
}

// Repeat the partial-index predicates literally. Otherwise SQLite may walk the
// active created-time index once per group to satisfy ORDER BY ... LIMIT 50.
// Keep case folding for older libraries containing mixed-case extensions.
const HASH_MEMBERS: &str = "INDEXED BY idx_items_active_blake3
    WHERE trashed_at_ms IS NULL AND blake3_hash IS NOT NULL AND blake3_hash = ?1";
const HASH_MEMBERS_EXCLUDING: &str = "INDEXED BY idx_items_active_blake3
    WHERE trashed_at_ms IS NULL AND blake3_hash IS NOT NULL AND blake3_hash = ?1
      AND NOT EXISTS (
          SELECT 1 FROM item_folders lif
          WHERE lif.item_id = items.id
            AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
      )";
const SIZE_MEMBERS: &str = "INDEXED BY idx_items_active_dup
    WHERE trashed_at_ms IS NULL AND size_bytes > 0 AND size_bytes = ?1
      AND width = ?2 AND height = ?3 AND LOWER(ext) = ?4
      AND (items.blake3_hash IS NULL OR NOT EXISTS (
          SELECT 1 FROM items AS other INDEXED BY idx_items_active_blake3
          WHERE other.trashed_at_ms IS NULL AND other.blake3_hash IS NOT NULL
            AND other.blake3_hash = items.blake3_hash AND other.id != items.id
      ))";
const SIZE_MEMBERS_EXCLUDING: &str = "INDEXED BY idx_items_active_dup
    WHERE trashed_at_ms IS NULL AND size_bytes > 0 AND size_bytes = ?1
      AND width = ?2 AND height = ?3 AND LOWER(ext) = ?4
      AND NOT EXISTS (
          SELECT 1 FROM item_folders lif
          WHERE lif.item_id = items.id
            AND lif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?5))
      )
      AND (items.blake3_hash IS NULL OR NOT EXISTS (
          SELECT 1 FROM items AS other INDEXED BY idx_items_active_blake3
          WHERE other.trashed_at_ms IS NULL AND other.blake3_hash IS NOT NULL
            AND other.blake3_hash = items.blake3_hash AND other.id != items.id
            AND NOT EXISTS (
                SELECT 1 FROM item_folders olif
                WHERE olif.item_id = other.id
                  AND olif.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?5))
            )
      ))";

fn member_sql(predicate: &str) -> String {
    format!(
        "SELECT id, eagle_id, name, ext, size_bytes, width, height, created_at_ms
         FROM items {predicate} ORDER BY created_at_ms ASC, id ASC LIMIT 50"
    )
}

fn member_rows(
    conn: &rusqlite::Connection,
    predicate: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Vec<DuplicateRow> {
    conn.prepare_cached(&member_sql(predicate))
        .and_then(|mut stmt| {
            stmt.query_map(args, |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })
            .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default()
}

/// OKLab bins (see `phoenix_media::palette::srgb_to_oklab_bin`: `L<<5 | a<<2 | b`, with `L` in
/// `0..4`, `a` in `0..8` over `-0.4..0.4`, `b` in `0..4` over `-0.4..0.4`) whose bin centre falls
/// into the hue bucket. Monochrome takes the neutral-axis bins at every lightness.
pub fn bins_for_color(bucket: ColorFilterBucket) -> Vec<u8> {
    let mut out = Vec::new();
    for l_bin in 0u8..4 {
        for a_bin in 0u8..8 {
            for b_bin in 0u8..4 {
                let a = (f32::from(a_bin) + 0.5) / 8.0 * 0.8 - 0.4;
                let b = (f32::from(b_bin) + 0.5) / 4.0 * 0.8 - 0.4;
                let chroma = (a * a + b * b).sqrt();
                // Bin centres sit at |a| >= 0.05 and |b| >= 0.1, so the four central (a, b)
                // columns (chroma ~0.112) are the neutral axis; the next ring is >= 0.18.
                let neutral = chroma < 0.12;
                let hit = if bucket == ColorFilterBucket::Monochrome {
                    neutral
                } else if neutral {
                    false
                } else {
                    let hue = b.atan2(a).to_degrees().rem_euclid(360.0);
                    ColorFilterBucket::from_oklab_hue(hue) == bucket
                };
                if hit {
                    out.push((l_bin << 5) | (a_bin << 2) | b_bin);
                }
            }
        }
    }
    out
}

/// Side of a hovered folder tile where dragged items will be inserted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderDropSide {
    Before,
    After,
}

/// Active manual-order drop cue on one grid tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileDropHover {
    pub item: ItemId,
    pub side: FolderDropSide,
}

/// Reversible delta of `(item_id, position)` rows changed by a manual folder reorder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderReorderDiff {
    pub before: Vec<(ItemId, i64)>,
    pub after: Vec<(ItemId, i64)>,
}

const FOLDER_POS_STEP: i64 = 1024;

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn compute_reordered_ids(
    current: &[ItemId],
    moved_ids: &[ItemId],
    before_id: ItemId,
) -> Option<Vec<ItemId>> {
    compute_reordered_ids_at(current, moved_ids, before_id, FolderDropSide::Before)
}

pub(crate) fn compute_reordered_ids_at(
    current: &[ItemId],
    moved_ids: &[ItemId],
    target_id: ItemId,
    side: FolderDropSide,
) -> Option<Vec<ItemId>> {
    if moved_ids.is_empty() || moved_ids.contains(&target_id) {
        return None;
    }
    let moved_set: HashSet<ItemId> = moved_ids.iter().copied().collect();
    let ordered_moved: Vec<ItemId> = current
        .iter()
        .copied()
        .filter(|id| moved_set.contains(id))
        .collect();
    if ordered_moved.is_empty() {
        return None;
    }
    let mut remaining: Vec<ItemId> = current
        .iter()
        .copied()
        .filter(|id| !moved_set.contains(id))
        .collect();
    let target_idx = remaining.iter().position(|id| *id == target_id)?;
    let insert_idx = match side {
        FolderDropSide::Before => target_idx,
        FolderDropSide::After => target_idx + 1,
    };
    remaining.splice(insert_idx..insert_idx, ordered_moved);
    (remaining != current).then_some(remaining)
}

/// Computes the minimal `(item_id, position)` updates needed to realize `reordered` from `current`.
pub(crate) fn compute_minimal_position_updates(
    current: &[(ItemId, i64)],
    reordered: &[ItemId],
) -> FolderReorderDiff {
    let old_by_id: HashMap<ItemId, i64> = current.iter().copied().collect();
    let Some(first_diff) = reordered
        .iter()
        .zip(current.iter())
        .position(|(a, (b, _))| a != b)
    else {
        return FolderReorderDiff {
            before: Vec::new(),
            after: Vec::new(),
        };
    };
    let last_diff = reordered
        .iter()
        .zip(current.iter())
        .rposition(|(a, (b, _))| a != b)
        .unwrap_or(first_diff);

    // Candidate A: permute existing positions strictly within [first_diff..=last_diff].
    let slice_pos: Vec<i64> = current[first_diff..=last_diff]
        .iter()
        .map(|(_, p)| *p)
        .collect();
    let slice_ok = slice_pos.windows(2).all(|w| w[0] < w[1])
        && (first_diff == 0 || current[first_diff - 1].1 < slice_pos[0])
        && (last_diff + 1 >= current.len()
            || slice_pos[slice_pos.len() - 1] < current[last_diff + 1].1);
    let slice_diff = slice_ok.then(|| {
        let mut before = Vec::new();
        let mut after = Vec::new();
        for (off, &new_pos) in slice_pos.iter().enumerate() {
            let id = reordered[first_diff + off];
            let old_pos = old_by_id[&id];
            if old_pos != new_pos {
                before.push((id, old_pos));
                after.push((id, new_pos));
            }
        }
        FolderReorderDiff { before, after }
    });

    // Candidate B: O(M) insertion at head, tail, or inside an integer gap.
    let gap_diff = try_gap_insertion(current, reordered, &old_by_id);
    match (slice_diff, gap_diff) {
        (Some(a), Some(b)) => {
            if b.after.len() < a.after.len() {
                return b;
            }
            return a;
        }
        (Some(a), None) => return a,
        (None, Some(b)) => return b,
        (None, None) => {}
    }

    let mut before = Vec::new();
    let mut after = Vec::new();
    for (idx, &id) in reordered.iter().enumerate() {
        let new_pos = (idx as i64) * FOLDER_POS_STEP;
        let old_pos = old_by_id[&id];
        if old_pos != new_pos {
            before.push((id, old_pos));
            after.push((id, new_pos));
        }
    }
    FolderReorderDiff { before, after }
}

fn try_gap_insertion(
    current: &[(ItemId, i64)],
    reordered: &[ItemId],
    old_by_id: &HashMap<ItemId, i64>,
) -> Option<FolderReorderDiff> {
    if !current.windows(2).all(|w| w[0].1 < w[1].1) {
        return None;
    }
    let pos: Vec<i64> = reordered.iter().map(|id| old_by_id[id]).collect();
    let mut p = 1;
    while p < pos.len() && pos[p - 1] < pos[p] {
        p += 1;
    }
    if p == pos.len() {
        return None;
    }
    let mut s = pos.len() - 1;
    while s > 0 && pos[s - 1] < pos[s] {
        s -= 1;
    }
    let c1 = (p >= s).then(|| {
        let mut ins = p;
        while ins > 0 && pos[ins - 1] >= pos[p] {
            ins -= 1;
        }
        (ins, p)
    });
    let c2 = (p <= s).then(|| {
        let mut end = s + 1;
        while end < pos.len() && pos[p - 1] >= pos[end] {
            end += 1;
        }
        (p, end)
    });
    let mut best: Option<FolderReorderDiff> = None;
    for (ins, end) in [c1, c2].into_iter().flatten() {
        if ins >= end || end > reordered.len() {
            continue;
        }
        let left = (ins > 0).then(|| pos[ins - 1]);
        let right = (end < pos.len()).then(|| pos[end]);
        if let (Some(l), Some(r)) = (left, right)
            && l >= r
        {
            continue;
        }
        let m = end - ins;
        let assigned: Vec<i64> = match (left, right) {
            (None, Some(r)) => (0..m)
                .map(|k| r.saturating_sub(((m - k) as i64) * FOLDER_POS_STEP))
                .collect(),
            (Some(l), None) => (0..m)
                .map(|k| l.saturating_add(((k + 1) as i64) * FOLDER_POS_STEP))
                .collect(),
            (Some(l), Some(r)) if (r as i128) - (l as i128) > m as i128 => {
                let span = (r as i128) - (l as i128);
                (0..m)
                    .map(|k| (l as i128 + (span * ((k + 1) as i128)) / ((m + 1) as i128)) as i64)
                    .collect()
            }
            _ => continue,
        };
        if !assigned.windows(2).all(|w| w[0] < w[1])
            || left.is_some_and(|l| l >= assigned[0])
            || right.is_some_and(|r| assigned[m - 1] >= r)
        {
            continue;
        }
        let mut before = Vec::with_capacity(m);
        let mut after = Vec::with_capacity(m);
        for (k, &new_pos) in assigned.iter().enumerate() {
            let id = reordered[ins + k];
            let old_pos = old_by_id[&id];
            if old_pos != new_pos {
                before.push((id, old_pos));
                after.push((id, new_pos));
            }
        }
        if best.as_ref().is_none_or(|b| after.len() < b.after.len()) {
            best = Some(FolderReorderDiff { before, after });
        }
    }
    best
}

/// Stamps `items.modified_at_ms` for `ids` inside the caller's transaction so the daemon's
/// `/api/sync/delta` sees every desktop edit.
fn bump_items_modified(
    tx: &rusqlite::Transaction<'_>,
    ids: &[ItemId],
    stamp: i64,
) -> phoenix_core::Result<()> {
    let mut stmt = tx
        .prepare_cached("UPDATE items SET modified_at_ms = ?1 WHERE id = ?2")
        .map_err(storage_err)?;
    for id in ids {
        stmt.execute(params![stamp, id.0]).map_err(storage_err)?;
    }
    Ok(())
}

/// `true` when `s` is safe to splice into a single path component (no separators, `..`, or
/// Windows drive prefixes).
use phoenix_core::atomic_fs::is_plain_file_name;

fn is_decodable_image_ext(ext: &str) -> bool {
    if phoenix_core::ingest::is_raw_ext(ext) {
        return true;
    }
    matches!(
        ext.trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "tif"
            | "tiff"
            | "ico"
            | "svg"
            | "svgz"
            | "psd"
            | "heic"
            | "heif"
            | "avif"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "ttc"
    )
}

fn path_is_decodable_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_decodable_image_ext)
}

fn named_thumbnail(dir: &Path, name: &str) -> Option<PathBuf> {
    if !is_plain_file_name(name) {
        return None;
    }
    ["png", "jpg", "webp"]
        .into_iter()
        .map(|ext| dir.join(format!("{name}_thumbnail.{ext}")))
        .find(|path| path.is_file())
}

fn named_original(dir: &Path, name: &str, ext: &str) -> Option<PathBuf> {
    if !is_plain_file_name(name) || (!ext.is_empty() && !is_plain_file_name(ext)) {
        return None;
    }
    let path = if ext.is_empty() {
        dir.join(name)
    } else {
        dir.join(format!("{name}.{ext}"))
    };
    path.is_file().then_some(path)
}

// Both duplicate views need both paths. Share the original probe and at most
// one directory listing for renamed items or missing files.
fn duplicate_paths(dir: &Path, name: &str, ext: &str) -> (Option<PathBuf>, Option<PathBuf>) {
    let original = named_original(dir, name, ext);
    let thumb = named_thumbnail(dir, name).or_else(|| {
        original
            .as_ref()
            .filter(|_| is_decodable_image_ext(ext))
            .cloned()
    });
    if original.is_some() && thumb.is_some() {
        return (thumb, original);
    }
    let found = scan_info_dir(dir, name, ext);
    let thumb = thumb.or_else(|| found.thumbnail.clone()).or_else(|| {
        found
            .asset
            .as_ref()
            .filter(|p| path_is_decodable_image(p))
            .cloned()
    });
    (thumb, original.or(found.asset).or(found.thumbnail))
}

/// What one Eagle `<id>.info` directory actually contains.
struct InfoFiles {
    asset: Option<PathBuf>,
    thumbnail: Option<PathBuf>,
}

/// Matches the original and its `_thumbnail` sidecar against the real directory listing, so
/// renamed items, special characters (`#`, `%`, unicode, spaces) and alternate extensions
/// (`JPG` vs `jpg`, `jpeg` vs `jpg`) all resolve. Never builds a path from `name`/`ext`.
fn scan_info_dir(info_dir: &Path, name: &str, ext: &str) -> InfoFiles {
    let mut files: Vec<(PathBuf, String, u64)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(info_dir) {
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().into_owned();
            // Never pick macOS AppleDouble resource forks (`._*`), `.DS_Store`, or metadata.json.
            if fname.starts_with("._")
                || fname.eq_ignore_ascii_case(".DS_Store")
                || fname.eq_ignore_ascii_case("metadata.json")
            {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            files.push((entry.path(), fname, size));
        }
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    let stem_of = |f: &str| {
        f.rsplit_once('.')
            .map_or(f.to_string(), |(s, _)| s.to_string())
    };
    let is_thumb = |f: &str| stem_of(f).ends_with("_thumbnail");

    let wanted = if ext.is_empty() {
        name.to_string()
    } else {
        format!("{name}.{}", ext.trim_start_matches('.'))
    };
    let expect_funscript = ext.eq_ignore_ascii_case("funscript");
    let is_funscript_name = |f: &str| {
        f.rsplit_once('.')
            .is_some_and(|(_, e)| e.eq_ignore_ascii_case("funscript"))
    };
    let originals: Vec<&(PathBuf, String, u64)> = files
        .iter()
        .filter(|(_, f, _)| !is_thumb(f) && (expect_funscript || !is_funscript_name(f)))
        .collect();
    // Exact filename match checks all files first so an original whose own name ends in
    // `_thumbnail` (e.g. `shot_thumbnail.png`) is still recognized as the primary asset.
    let asset = files
        .iter()
        .find(|(_, f, _)| *f == wanted)
        .or_else(|| {
            files
                .iter()
                .find(|(_, f, _)| f.eq_ignore_ascii_case(&wanted))
        })
        .or_else(|| {
            originals
                .iter()
                .copied()
                .find(|(_, f, _)| stem_of(f) == name)
        })
        .or_else(|| originals.iter().copied().max_by_key(|(_, _, size)| *size))
        .map(|(p, _, _)| p.clone());

    let asset_stem = asset
        .as_ref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned());
    let thumbnail = asset_stem
        .and_then(|stem| {
            let sidecar = format!("{stem}_thumbnail");
            files
                .iter()
                .find(|(p, f, _)| Some(p) != asset.as_ref() && stem_of(f) == sidecar)
                .map(|(p, _, _)| p.clone())
        })
        .or_else(|| {
            files
                .iter()
                .find(|(p, f, _)| Some(p) != asset.as_ref() && is_thumb(f))
                .map(|(p, _, _)| p.clone())
        });
    InfoFiles { asset, thumbnail }
}

/// The id of the tag called `name` (compared without case, the oldest wins), created without a
/// group when missing. A tag that exists in another case is reused, never duplicated.
fn find_or_insert_tag_preserving_group(
    conn: &rusqlite::Connection,
    name: &str,
) -> phoenix_core::Result<TagId> {
    let existing = |conn: &rusqlite::Connection| -> phoenix_core::Result<Option<u32>> {
        match conn.query_row(
            "SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE ORDER BY id LIMIT 1",
            [name],
            |row| row.get::<_, u32>(0),
        ) {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(phoenix_core::PhoenixError::Storage(e.to_string())),
        }
    };
    if let Some(id) = existing(conn)? {
        return Ok(TagId(id));
    }
    conn.execute(
        "INSERT OR IGNORE INTO tags (name, group_id) VALUES (?1, NULL)",
        [name],
    )
    .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
    existing(conn)?
        .map(TagId)
        .ok_or_else(|| phoenix_core::PhoenixError::Storage("tag was not created".into()))
}

fn parse_media_kind(s: &str) -> MediaKind {
    match s.to_ascii_lowercase().as_str() {
        "image" => MediaKind::Image,
        "animated_image" | "gif" => MediaKind::AnimatedImage,
        "video" => MediaKind::Video,
        _ => MediaKind::Other,
    }
}

/// [`LiveLibrary::tag_counts_of_items`] answered from SQLite.
fn query_tag_counts(
    conn: &rusqlite::Connection,
    ids: &[ItemId],
) -> rusqlite::Result<Vec<(TagId, u32)>> {
    let mut counts: HashMap<u32, u32> = HashMap::new();
    for chunk in ids.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT tag_id, COUNT(*) FROM item_tags \
             WHERE suggested = 0 AND item_id IN ({marks}) GROUP BY tag_id"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter().map(|i| i.0)), |r| {
            Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?))
        })?;
        for row in rows {
            let (tag, count) = row?;
            *counts.entry(tag).or_default() += count;
        }
    }
    let mut out: Vec<(TagId, u32)> = counts.into_iter().map(|(t, c)| (TagId(t), c)).collect();
    crate::fast_catalog::sort_tag_counts(&mut out);
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use phoenix_core::{Tag, TagGroup, TagGroupId};
    use phoenix_db::items::ItemRepository;

    #[test]
    fn tag_counts_of_items_match_between_sql_and_the_warm_catalog() {
        let (lib, dir) = seeded_library("tag-counts");
        let all: Vec<ItemId> = (1..=4).map(ItemId).collect();
        let tag = |name: &str| {
            let db = lib.db.lock().unwrap_or_else(|e| e.into_inner());
            db.conn()
                .execute("INSERT OR IGNORE INTO tags (name) VALUES (?1)", [name])
                .expect("tag");
            db.conn()
                .query_row("SELECT id FROM tags WHERE name = ?1", [name], |r| {
                    r.get::<_, u32>(0)
                })
                .map(TagId)
                .expect("tag id")
        };
        let (a, b) = (tag("count-a"), tag("count-b"));
        {
            let db = lib.db.lock().unwrap_or_else(|e| e.into_inner());
            for (item, tag, suggested) in [(1, a, 0), (2, a, 0), (3, a, 1), (2, b, 0)] {
                db.conn()
                    .execute(
                        "INSERT OR REPLACE INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                         VALUES (?1, ?2, ?3, 'test', 1)",
                        params![item, tag.0, suggested],
                    )
                    .expect("assign");
            }
        }
        let mut query = all.clone();
        query.push(ItemId(2));
        query.push(ItemId(9_999));
        let from_sql = lib.tag_counts_of_items(&query);
        assert!(
            from_sql.contains(&(a, 2)),
            "suggested rows do not count: {from_sql:?}"
        );
        assert!(from_sql.contains(&(b, 1)), "{from_sql:?}");

        let conn = open_read_only(&lib.db_path).expect("conn");
        let cat = FastCatalog::build_from_conn(&conn).expect("catalog");
        assert_eq!(cat.confirmed_tag_counts(&query), from_sql);
        lib.install_fresh_catalog_for_test(cat);
        assert_eq!(lib.tag_counts_of_items(&query), from_sql);
        assert!(lib.tag_counts_of_items(&[]).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_preserves_disk_resolution_and_add_tag_preserves_group_id() {
        let dir =
            std::env::temp_dir().join(format!("phoenix-desktop-lib-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eagle_root = dir.join("Demo.library");
        let info_dir = eagle_root.join("images").join("EAGLE12345678.info");
        std::fs::create_dir_all(&info_dir).expect("info dir");
        std::fs::write(info_dir.join("metadata.json"), b"{}").expect("meta");
        let orig = info_dir.join("original_disk_name.jpg");
        let thumb = info_dir.join("original_disk_name_thumbnail.png");
        std::fs::write(&orig, b"jpg").expect("orig");
        std::fs::write(&thumb, b"png").expect("thumb");

        let db_path = dir.join("phoenix.db");
        {
            let mut db = PhoenixDb::open(&db_path).expect("open db");
            db.conn()
                .execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [eagle_root.to_string_lossy().as_ref()],
                )
                .expect("library_root");
            let gid = db
                .upsert_tag_group(&TagGroup {
                    id: TagGroupId(0),
                    name: "Mood".to_string(),
                    color_hex: "#a855f7".to_string(),
                    collapsed_by_default: false,
                })
                .expect("group");
            db.upsert_tag(&Tag {
                id: TagId(0),
                name: "warm".to_string(),
                group_id: Some(gid),
                parent_id: None,
            })
            .expect("tag");
            db.upsert_items_batch(&[Item {
                id: ItemId(1),
                eagle_id: EagleId("EAGLE12345678".to_string()),
                name: "original_disk_name".to_string(),
                ext: "jpg".to_string(),
                kind: MediaKind::Image,
                size_bytes: 3,
                width: 100,
                height: 100,
                duration_ms: None,
                created_at_ms: 1,
                modified_at_ms: 1,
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
                folders: Vec::new(),
                tags: Vec::new(),
                palettes: Vec::new(),
                eagle_extra_json: None,
            }])
            .expect("seed item");
        }

        let lib = LiveLibrary::open(&db_path).expect("open live lib");
        lib.set_name(ItemId(1), "renamed_in_phoenix_only")
            .expect("rename");
        assert_eq!(
            lib.resolve_thumb_for_item(ItemId(1)).as_deref(),
            Some(thumb.as_path())
        );
        assert_eq!(
            lib.resolve_original_for_item(ItemId(1)).as_deref(),
            Some(orig.as_path())
        );

        lib.add_tag(ItemId(1), "warm", 100).expect("add tag");
        let db = lib.db.lock().unwrap();
        let gid: Option<u32> = db
            .conn()
            .query_row("SELECT group_id FROM tags WHERE name = 'warm'", [], |r| {
                r.get(0)
            })
            .expect("group_id");
        assert!(gid.is_some(), "existing tag group_id must be preserved");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Folder engine, duplicates, filters, mutations ───────────────────────────────────

    /// Seeds a library with a 7-level chain plus two sibling subfolders (see `seeded_library`).
    ///
    /// ```text
    /// 1 Root [i1] └ 2 A └ 3 B [i2] └ 4 C └ 5 D └ 6 E [i3 i4] └ 7 F [i5]
    ///                  ├ 8 Sib1 [i6]
    ///                  └ 9 Sib2 [i6 i7]   (i6 is filed in BOTH siblings)
    /// ```
    pub(crate) fn seeded_library(tag: &str) -> (LiveLibrary, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-desktop-seed-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("Seed.library");
        std::fs::create_dir_all(root.join("images")).expect("images dir");
        let db_path = dir.join("phoenix.db");
        {
            let db = PhoenixDb::open(&db_path).expect("open db");
            let c = db.conn();
            c.execute(
                "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [root.to_string_lossy().as_ref()],
            )
            .expect("root");
            let folders = [
                (1, None, "Root"),
                (2, Some(1), "A"),
                (3, Some(2), "B"),
                (4, Some(3), "C"),
                (5, Some(4), "D"),
                (6, Some(5), "E"),
                (7, Some(6), "F"),
                (8, Some(2), "Sib1"),
                (9, Some(2), "Sib2"),
            ];
            for (id, parent, name) in folders {
                c.execute(
                    "INSERT INTO folders (id, parent_id, name) VALUES (?1, ?2, ?3)",
                    params![id, parent, name],
                )
                .expect("folder");
            }
            // (id, ext, kind, size, w, h)
            let items = [
                (1, "jpg", "image", 100, 10, 10),
                (2, "jpg", "image", 100, 10, 10),
                (3, "png", "image", 500, 20, 20),
                (4, "png", "image", 500, 20, 20),
                (5, "pdf", "other", 900, 0, 0),
                (6, "mp4", "video", 1_000, 64, 36),
                (7, "gif", "animated_image", 2_000, 8, 8),
            ];
            for (id, ext, kind, size, w, h) in items {
                c.execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height,
                                        created_at_ms, modified_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?1, ?1)",
                    params![
                        id,
                        format!("EAGLE{id:08}"),
                        format!("item{id}"),
                        ext,
                        kind,
                        size,
                        w,
                        h
                    ],
                )
                .expect("item");
            }
            let memberships = [
                (1, 1),
                (2, 3),
                (3, 6),
                (4, 6),
                (5, 7),
                (6, 8),
                (6, 9),
                (7, 9),
            ];
            for (item, folder) in memberships {
                c.execute(
                    "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?1)",
                    params![item, folder],
                )
                .expect("membership");
            }
            let hash = vec![7u8; 32];
            for id in [1, 2] {
                c.execute(
                    "UPDATE items SET blake3_hash = ?1 WHERE id = ?2",
                    params![hash, id],
                )
                .expect("hash");
            }
        }
        (LiveLibrary::open(&db_path).expect("open live"), dir)
    }

    /// Adds `n` image items (ids 1000..) so queries cross the 512-row first-paint boundary.
    pub(crate) fn seed_many_items(lib: &LiveLibrary, n: u32) {
        let mut db = lib.db.lock().unwrap();
        let tx = db.conn_mut().transaction().expect("tx");
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height,
                                        created_at_ms, modified_at_ms)
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 10, 40, 30, ?1, ?1)",
                )
                .expect("prepare");
            for i in 0..n {
                let id = 1_000 + i;
                stmt.execute(params![id, format!("EAGLE{id:08}"), format!("bulk{id}")])
                    .expect("bulk item");
            }
        }
        tx.commit().expect("commit");
    }

    fn base_query(folder: Option<u32>, subs: bool) -> LiveQuery {
        LiveQuery {
            folder: folder.map(FolderId),
            search: String::new(),
            filter: Filter::default(),
            include_subfolders: subs,
            orientation: None,
            color: None,
            untagged_only: false,
            unsorted_only: false,
            trash_view: false,
            sort_key: SortKey::CreatedAt,
            sort_dir: SortDir::Asc,
            extra: Default::default(),
        }
    }

    fn page(lib: &LiveLibrary, folder: Option<u32>, subs: bool) -> LiveQueryPage {
        lib.query_first_page(&base_query(folder, subs), 100, None)
            .expect("query")
    }

    /// Ids of the full snapshot of `query` (no LIMIT, no COUNT).
    fn snapshot_ids(lib: &LiveLibrary, query: &LiveQuery) -> Vec<u32> {
        lib.query_snapshot(query, None)
            .expect("snapshot")
            .ids
            .clone()
    }

    fn ids(p: &LiveQueryPage) -> Vec<u32> {
        p.items.iter().map(|i| i.id.0).collect()
    }

    #[test]
    fn bootstrap_counts_are_exact_across_seven_levels() {
        let (lib, dir) = seeded_library("counts");
        let b = lib.bootstrap().expect("bootstrap");
        assert_eq!(b.initial_folder, None, "never force a folder");
        let m = |id: u32| b.folder_meta[&FolderId(id)].clone();
        let direct: Vec<u32> = (1..=9).map(|i| m(i).direct_item_count).collect();
        assert_eq!(direct, vec![1, 0, 1, 0, 0, 2, 1, 1, 2]);
        let recursive: Vec<u32> = (1..=9).map(|i| m(i).recursive_item_count).collect();
        assert_eq!(recursive, vec![8, 7, 4, 3, 3, 3, 1, 1, 2]);
        let kids: Vec<u32> = (1..=9).map(|i| m(i).child_count).collect();
        assert_eq!(kids, vec![1, 3, 1, 1, 1, 1, 0, 0, 0]);
        assert_eq!(m(2).set_count, 3);
        assert!(m(2).has_children && !m(2).has_direct_items);
        assert!(m(6).has_children && m(6).has_direct_items);
        assert!(!m(7).has_children && m(7).has_direct_items);
        assert!(b.folders.iter().all(|f| !b.folder_meta[&f.id].is_creator));
        let f2 = b.folders.iter().find(|f| f.id == FolderId(2)).unwrap();
        assert_eq!(f2.item_count, 7, "Folder.item_count is the recursive count");
        assert_eq!(b.total_items, 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn folder_stats_handle_very_deep_chains_without_recursion() {
        let n = 200_000u32;
        let folders: Vec<Folder> = (0..n)
            .map(|i| Folder {
                id: FolderId(i + 1),
                eagle_id: None,
                parent_id: (i > 0).then_some(FolderId(i)),
                name: String::new(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 0,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                item_count: 0,
                unseen_count: 0,
                eagle_extra_json: None,
            })
            .collect();
        let direct = HashMap::from([(n, 5u32)]); // 5 items in the deepest folder
        let stats = compute_folder_stats(&folders, &direct);
        assert_eq!(stats.recursive[0], 5);
        assert_eq!(stats.recursive[(n - 1) as usize], 5);
        assert_eq!(stats.child_count[0], 1);
    }

    #[test]
    fn folder_stats_survive_cycles_and_orphans() {
        let mk = |id: u32, parent: Option<u32>| Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: parent.map(FolderId),
            name: String::new(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            item_count: 0,
            unseen_count: 0,
            eagle_extra_json: None,
        };
        // 1 <-> 2 cycle, 3 self-parent, 4 orphan (missing parent 99), 5 healthy child of 4.
        let folders = vec![
            mk(1, Some(2)),
            mk(2, Some(1)),
            mk(3, Some(3)),
            mk(4, Some(99)),
            mk(5, Some(4)),
        ];
        let direct = HashMap::from([(1, 1), (2, 2), (3, 3), (4, 4), (5, 5)]);
        let s = compute_folder_stats(&folders, &direct);
        assert_eq!(s.recursive, vec![1, 2, 3, 9, 5]);
    }

    #[test]
    fn include_subfolders_returns_descendants_without_duplicates() {
        let (lib, dir) = seeded_library("subs");
        // Direct-only: A has no items of its own (this was the "folders don't load" bug).
        assert!(page(&lib, Some(2), false).items.is_empty());
        // With subfolders: i6 sits in two sibling folders but appears once.
        let p = page(&lib, Some(2), true);
        assert_eq!(ids(&p), vec![2, 3, 4, 5, 6, 7]);
        assert_eq!(p.items.len(), 6);
        assert_eq!(snapshot_ids(&lib, &base_query(Some(2), true)).len(), 6);
        assert_eq!(ids(&page(&lib, Some(1), true)), vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(ids(&page(&lib, Some(1), false)), vec![1]);
        assert_eq!(ids(&page(&lib, Some(6), true)), vec![3, 4, 5]);
        assert_eq!(snapshot_ids(&lib, &base_query(None, true)).len(), 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Builds the [`FastCatalog`] synchronously (tests never spawn the background build).
    pub(crate) fn install_catalog(lib: &LiveLibrary) {
        let conn = open_read_only(&lib.db_path).expect("read-only conn");
        let cat = FastCatalog::build_from_conn(&conn).expect("catalog");
        let dv = lib.current_data_version();
        *lib.catalog.write().unwrap() = Some((AtomicI64::new(dv), cat));
        assert!(lib.with_fresh_catalog(|_| ()).is_some(), "catalog is fresh");
    }

    #[test]
    fn all_tags_counts_from_the_catalog_match_the_sql_fallback() {
        let (lib, dir) = seeded_library("top-tags");
        lib.add_tag(ItemId(1), "alpha", 1).unwrap();
        lib.add_tag(ItemId(2), "alpha", 1).unwrap();
        // Non-ASCII names with tied counts: SQLite's NOCASE folds ASCII only, so a SQL `ORDER BY`
        // would put "Äb" before "äa"; both paths use the Unicode fold and agree.
        lib.add_tag(ItemId(3), "Äb", 1).unwrap();
        lib.add_tag(ItemId(4), "Äb", 1).unwrap();
        lib.add_tag(ItemId(5), "äa", 1).unwrap();
        lib.add_tag(ItemId(6), "äa", 1).unwrap();
        // A tag on a trashed item still counts, on both paths (as in the Quick Switcher).
        lib.add_tag(ItemId(7), "trashy", 1).unwrap();
        lib.exec_sql_for_test("UPDATE items SET trashed_at_ms = 5 WHERE id = 7");
        // One tag with both a confirmed and a suggested row counts only the confirmed one.
        lib.add_tag(ItemId(1), "mixed", 1).unwrap();
        lib.exec_sql_for_test(
            "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
             SELECT 2, id, 1, 'ai', 0 FROM tags WHERE name = 'mixed';
             INSERT INTO tags (id, name) VALUES (900, 'only-suggested');
             INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
             VALUES (5, 900, 1, 'ai', 0);",
        );
        let sql = lib.top_tags(300);
        assert!(
            lib.with_fresh_catalog(|_| ()).is_none(),
            "no catalog yet: the SQL path ran"
        );
        install_catalog(&lib);
        let from_catalog = lib.top_tags(300);
        assert_eq!(
            from_catalog, sql,
            "same tags, counts and order on both paths"
        );
        let names: Vec<(&str, u32)> = from_catalog.iter().map(|t| (t.1.as_str(), t.3)).collect();
        assert_eq!(
            names,
            vec![
                ("alpha", 2),
                ("äa", 2),
                ("Äb", 2),
                ("mixed", 1),
                ("trashy", 1)
            ]
        );
        assert_eq!(lib.top_tags(2).len(), 2, "the limit applies");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prewarming_resolves_thumbnails_from_the_catalog_and_never_falls_back_to_sql() {
        let (lib, dir) = seeded_library("prewarm");
        let thumb_dir = dir.join("Seed.library/images/EAGLE00000001.info");
        std::fs::create_dir_all(&thumb_dir).unwrap();
        std::fs::write(thumb_dir.join("item1_thumbnail.png"), b"not a real png").unwrap();
        let queries: Vec<LiveQuery> = crate::fast_catalog::DEFAULT_SMART_VIEW_KEYS
            .iter()
            .map(|&key| FastCatalog::smart_view_query(key))
            .collect();
        let never = || false;
        // No catalog: it stops at once, whatever SQLite could answer.
        assert_eq!(lib.prewarm_queries(&queries, &never), Prewarm::Stale);
        assert!(lib.cached_thumb_paths(&[1]).is_empty());
        install_catalog(&lib);
        // A folder that needs SQLite (manual order, direct) is skipped, not answered by SQL.
        let manual = LiveQuery {
            folder: Some(FolderId(1)),
            include_subfolders: false,
            sort_key: SortKey::ManualFolderOrder,
            ..LiveQuery::default()
        };
        assert!(lib.catalog_first_page_ids(&manual, 8).is_none());
        let mut all = queries.clone();
        all.push(manual);
        assert_eq!(
            lib.prewarm_queries(&all, &never),
            Prewarm::Skipped,
            "the manual-order folder was not warmed, so the run is not Done"
        );
        assert_eq!(lib.prewarm_queries(&queries, &never), Prewarm::Done);
        assert!(
            lib.cached_thumb_paths(&[1]).contains_key(&ItemId(1)),
            "the first page was hydrated, so its thumbnail is resolved"
        );
        assert_eq!(lib.prewarm_queries(&queries, &|| true), Prewarm::Cancelled);
        // A foreign commit makes the catalog stale: nothing is read from it, nothing is warmed.
        let other = rusqlite::Connection::open(&lib.db_path).expect("the daemon's connection");
        other
            .execute("UPDATE items SET name = 'x' WHERE id = 1", [])
            .unwrap();
        assert!(lib.catalog_first_page_ids(&queries[0], 8).is_none());
        assert_eq!(lib.prewarm_queries(&queries, &never), Prewarm::Stale);
        assert!(lib.random_folder_candidates().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_random_image_is_a_live_photo_from_the_catalog_alone() {
        let (lib, dir) = seeded_library("random-image");
        assert!(
            lib.random_live_image(1, &[]).is_none(),
            "cold catalog: no SQL fallback"
        );
        install_catalog(&lib);
        let mut seen = std::collections::HashSet::new();
        for seed in 0..400u64 {
            let id = lib
                .random_live_image(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), &[])
                .expect("a photo")
                .0;
            seen.insert(id);
        }
        // Photos are items 1-4 (images) and 7 (animated); the PDF (5) and video (6) never come up.
        assert!(
            seen.iter().all(|id| [1, 2, 3, 4, 7].contains(id)),
            "{seen:?}"
        );
        assert!(seen.len() >= 4, "it actually varies: {seen:?}");
        // Trashed photos are never picked, and with none left there is no pick.
        lib.exec_sql_for_test("UPDATE items SET trashed_at_ms = 5 WHERE id IN (1, 2, 3)");
        install_catalog(&lib);
        for seed in 0..200u64 {
            let id = lib
                .random_live_image(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), &[])
                .expect("a photo")
                .0;
            assert!([4, 7].contains(&id), "{id}");
        }
        lib.exec_sql_for_test("UPDATE items SET trashed_at_ms = 5 WHERE id IN (4, 7)");
        install_catalog(&lib);
        assert!(lib.random_live_image(9, &[]).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn random_folder_candidates_are_the_folders_that_hold_items() {
        let (lib, dir) = seeded_library("random-candidates");
        let candidates = |lib: &LiveLibrary| -> Vec<u32> {
            lib.random_folder_candidates()
                .expect("fresh catalog")
                .into_iter()
                .map(|f| f.0)
                .collect()
        };
        install_catalog(&lib);
        assert_eq!(
            candidates(&lib),
            vec![1, 3, 6, 7, 8, 9],
            "folders 2, 4, 5 hold no item directly"
        );
        // Folder 7 holds only item 5: trash it and the folder is no candidate (its click would
        // show an empty grid), while folders that keep a live item stay.
        lib.exec_sql_for_test("UPDATE items SET trashed_at_ms = 5 WHERE id = 5");
        install_catalog(&lib);
        assert_eq!(
            candidates(&lib),
            vec![1, 3, 6, 8, 9],
            "a trash-only folder is left out"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_burst_of_foreign_commits_costs_one_rebuild_once_it_settles() {
        let (lib, dir) = seeded_library("foreign-burst");
        install_catalog(&lib);
        let other = rusqlite::Connection::open(&lib.db_path).expect("the daemon's connection");
        // The daemon applying a batch: many commits in quick succession. Every query meanwhile
        // answers from SQLite (the stale catalog is held, never read), and none of them drops
        // the catalog to rebuild it.
        for n in 0..60 {
            other
                .execute(
                    "UPDATE items SET name = ?1 WHERE id = 1",
                    [format!("batch {n}")],
                )
                .expect("foreign commit");
            assert!(
                lib.with_fresh_catalog(|_| ()).is_none(),
                "stale catalog is not used"
            );
        }
        assert_eq!(
            lib.foreign_commits.rebuilds.load(Ordering::SeqCst),
            0,
            "no rebuild mid-burst"
        );
        assert!(
            lib.catalog_stamp().is_some(),
            "the stale catalog is held, not dropped"
        );
        // Once data_version stays put, the next query drops it and asks for one rebuild.
        std::thread::sleep(ForeignCommits::QUIET + std::time::Duration::from_millis(60));
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        assert_eq!(lib.foreign_commits.rebuilds.load(Ordering::SeqCst), 1);
        assert!(lib.catalog_stamp().is_none(), "dropped for the rebuild");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What the daemon's batch tag route does to the database: one transaction that adds tags
    /// to many items and stamps them, i.e. one foreign commit however many items it carries.
    fn tagger_flush(other: &rusqlite::Connection, round: u32) {
        other.execute_batch("BEGIN IMMEDIATE").expect("begin");
        other
            .execute(
                "INSERT OR IGNORE INTO tags (name, group_id) VALUES (?1, NULL)",
                [format!("ai-{round}")],
            )
            .expect("tag");
        let ids: Vec<i64> = other
            .prepare("SELECT id FROM items ORDER BY id LIMIT 8")
            .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect())
            .expect("ids");
        for id in ids {
            other
                .execute(
                    "INSERT OR IGNORE INTO item_tags
                       (item_id, tag_id, suggested, source, updated_at_ms)
                     SELECT ?1, id, 0, 'ai:wd3-v1', ?2 FROM tags WHERE name = ?3",
                    rusqlite::params![id, i64::from(round), format!("ai-{round}")],
                )
                .expect("assign");
            other
                .execute(
                    "UPDATE items SET modified_at_ms = modified_at_ms + 1 WHERE id = ?1",
                    [id],
                )
                .expect("stamp");
        }
        other.execute_batch("COMMIT").expect("commit");
    }

    /// The tagger flushes one batch transaction per gap (the daemon advertises the gap in
    /// `tagWrite.recommendedMinGapMs`, longer than `QUIET` plus a catalog rebuild). Every flush
    /// is one foreign commit: the catalog is held for `QUIET`, released once, rebuilt, and is
    /// fresh again before the next flush; the hold limit is never reached. The same eight
    /// items written as eight commits in a row would keep it held (see
    /// `a_burst_of_foreign_commits_costs_one_rebuild_once_it_settles`).
    #[test]
    fn a_tagger_that_flushes_batches_with_a_gap_leaves_the_catalog_fresh_between_flushes() {
        let (lib, dir) = seeded_library("tagger-cadence");
        install_catalog(&lib);
        let other = rusqlite::Connection::open(&lib.db_path).expect("the daemon's connection");
        let mut fresh_between = 0;
        for round in 1..=4u32 {
            tagger_flush(&other, round);
            assert!(
                lib.with_fresh_catalog(|_| ()).is_none(),
                "a flush makes the catalog stale: queries answer from SQLite"
            );
            assert!(lib.foreign_commits.is_holding());
            // The gap: the daemon is quiet, the desktop releases and rebuilds once.
            std::thread::sleep(quiet_period());
            assert!(lib.with_fresh_catalog(|_| ()).is_none());
            assert_eq!(
                lib.foreign_commits.rebuilds.load(Ordering::SeqCst),
                u64::from(round),
                "one rebuild per flush"
            );
            install_catalog(&lib);
            assert!(!lib.foreign_commits.is_holding());
            fresh_between += 1;
        }
        assert_eq!(fresh_between, 4, "fresh again before every next flush");
        assert!(
            ForeignCommits::MAX_HOLD > quiet_period() * 4,
            "the hold limit was never needed"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Measures what a rebuild of the catalog costs on a large library, which sets the gap a
    /// tagger must leave between flushes:
    /// `D9_FIXTURE=/path/fix.db cargo test --release -p phoenix-desktop catalog_build_time -- --ignored --nocapture`
    /// (the file is opened read-only).
    #[test]
    #[ignore = "benchmark: needs D9_FIXTURE"]
    fn catalog_build_time_on_a_large_library() {
        let path = PathBuf::from(std::env::var("D9_FIXTURE").expect("set D9_FIXTURE"));
        let conn = open_read_only(&path).expect("read-only conn");
        let started = std::time::Instant::now();
        let cat = FastCatalog::build_from_conn(&conn).expect("catalog");
        let built = started.elapsed();
        let warmed = cat.prewarm_smart_views();
        println!("BENCH catalog_build_s {:.1}", built.as_secs_f64());
        println!(
            "BENCH catalog_build_and_prewarm_s {:.1}",
            started.elapsed().as_secs_f64()
        );
        println!("BENCH smart_views_warmed {}", warmed.len());
    }

    /// Another process commits once; the catalog is held. Returns the second connection.
    fn held_catalog(lib: &LiveLibrary) -> rusqlite::Connection {
        install_catalog(lib);
        let other = rusqlite::Connection::open(&lib.db_path).expect("the daemon's connection");
        other
            .execute("UPDATE items SET name = 'by-daemon' WHERE id = 1", [])
            .expect("foreign commit");
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        assert!(lib.foreign_commits.is_holding(), "held");
        other
    }

    fn quiet_period() -> std::time::Duration {
        ForeignCommits::QUIET + std::time::Duration::from_millis(80)
    }

    #[test]
    fn the_palette_backfill_does_not_keep_a_held_catalog_from_settling() {
        let (lib, dir) = seeded_library("held-backfill");
        seed_unfilled_palettes(&lib, 200, 3);
        let _other = held_catalog(&lib);
        // The desktop's own backfill keeps committing (bookkeeping, not foreign) while the
        // daemon's one commit is over. The quiet clock must run out regardless.
        let started = std::time::Instant::now();
        let mut steps = 0;
        while started.elapsed() < quiet_period() + ForeignCommits::QUIET {
            if lib.backfill_palette_keys(5).unwrap_or(0) > 0 {
                steps += 1;
            }
            assert!(lib.with_fresh_catalog(|_| ()).is_none());
            if lib.foreign_commits.rebuilds.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(steps > 3, "the backfill really was committing ({steps})");
        assert_eq!(
            lib.foreign_commits.rebuilds.load(Ordering::SeqCst),
            1,
            "the held catalog was released once the daemon went quiet"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_held_catalog_releases_without_waiting_for_another_query() {
        let (lib, dir) = seeded_library("held-recheck");
        let _other = held_catalog(&lib);
        assert_eq!(lib.foreign_commits.rebuilds.load(Ordering::SeqCst), 0);
        // The first held query armed one re-check, and only one.
        assert_eq!(
            lib.foreign_commits.hold(lib.current_data_version()),
            Hold::Keep { arm: false }
        );
        std::thread::sleep(quiet_period());
        // The one-shot (a helper thread in the app) re-reads data_version itself: no query.
        lib.recheck_catalog();
        assert_eq!(lib.foreign_commits.rebuilds.load(Ordering::SeqCst), 1);
        assert!(lib.catalog_stamp().is_none(), "dropped for the rebuild");
        // While commits keep coming the re-check holds again and arms the next one.
        let (lib, dir2) = seeded_library("held-recheck-busy");
        let other = held_catalog(&lib);
        other
            .execute("UPDATE items SET name = 'again' WHERE id = 1", [])
            .unwrap();
        lib.recheck_catalog();
        assert_eq!(lib.foreign_commits.rebuilds.load(Ordering::SeqCst), 0);
        assert_eq!(
            lib.foreign_commits.hold(lib.current_data_version()),
            Hold::Keep { arm: false },
            "the re-check re-armed"
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn the_desktops_own_edits_during_a_hold_start_no_rebuild() {
        let (lib, dir) = seeded_library("held-own-edit");
        let _other = held_catalog(&lib);
        // An edit the catalog can neither patch (it is stale) nor trust: it must not drop the
        // stale catalog and start a rebuild that would land stale too.
        lib.set_ratings(&[(ItemId(2), 4)]).unwrap();
        assert_eq!(lib.foreign_commits.rebuilds.load(Ordering::SeqCst), 0);
        assert!(lib.catalog_stamp().is_some(), "left in place");
        assert!(lib.with_fresh_catalog(|_| ()).is_none(), "and never read");
        // After the commits settle there is one rebuild, for the foreign commit and the edit.
        std::thread::sleep(quiet_period());
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        assert_eq!(lib.foreign_commits.rebuilds.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_held_catalog_is_not_ready_and_a_fresh_one_clears_the_episode() {
        let (lib, dir) = seeded_library("held-ready");
        install_catalog(&lib);
        assert!(lib.is_catalog_ready());
        assert!(lib.catalog_is_fresh());
        let _other = held_catalog(&lib);
        assert!(!lib.is_catalog_ready(), "held: callers treat it as cold");
        assert!(!lib.catalog_is_fresh());
        std::thread::sleep(quiet_period());
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        assert!(!lib.is_catalog_ready(), "dropped");
        // A rebuild lands: ready again, and the next burst starts a clean episode.
        install_catalog(&lib);
        assert!(lib.is_catalog_ready());
        assert!(!lib.foreign_commits.is_holding());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_reader_of_an_older_version_does_not_end_a_newer_hold() {
        let commits = ForeignCommits::default();
        let t0 = std::time::Instant::now();
        assert_eq!(commits.hold_at(6, t0), Hold::Keep { arm: true });
        // A reader that read data_version 5 (before the foreign commit) matches the old stamp.
        commits.fresh(5);
        assert!(commits.is_holding(), "the episode for version 6 goes on");
        commits.fresh(6);
        assert!(!commits.is_holding());
    }

    #[test]
    fn a_fresh_catalog_installed_during_a_hold_is_ready() {
        let (lib, dir) = seeded_library("fresh-during-hold");
        install_catalog(&lib);
        let other = rusqlite::Connection::open(&lib.db_path).expect("second connection");
        other
            .execute("UPDATE items SET name = 'by-daemon' WHERE id = 1", [])
            .expect("foreign commit");
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        assert!(lib.foreign_commits.is_holding());
        assert!(!lib.is_catalog_ready(), "held stale");
        // A rebuild lands before any query has seen it (installed directly, no query).
        let conn = open_read_only(&lib.db_path).expect("read-only conn");
        let cat = FastCatalog::build_from_conn(&conn).expect("catalog");
        let dv = lib.current_data_version();
        *lib.catalog.write().unwrap() = Some((AtomicI64::new(dv), cat));
        assert!(
            lib.foreign_commits.is_holding(),
            "no query has ended the episode yet"
        );
        assert!(
            lib.is_catalog_ready(),
            "but the catalog matches the database"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_episode_that_ends_without_a_release_does_not_leak_into_the_next_burst() {
        let commits = ForeignCommits::default();
        let t0 = std::time::Instant::now();
        assert_eq!(commits.hold_at(1, t0), Hold::Keep { arm: true });
        assert_eq!(
            commits.hold_at(2, t0 + ForeignCommits::QUIET / 2),
            Hold::Keep { arm: false }
        );
        // The catalog became fresh (a restamp, a rebuild): the episode is over.
        commits.fresh(2);
        assert!(!commits.is_holding());
        // Hours later another burst starts: held for the quiet period, not released at once
        // by the first episode's `held_since`.
        let later = t0 + ForeignCommits::MAX_HOLD * 100;
        assert_eq!(commits.hold_at(9, later), Hold::Keep { arm: true });
        assert_eq!(
            commits.hold_at(10, later + ForeignCommits::QUIET / 2),
            Hold::Keep { arm: false }
        );
        assert_eq!(
            commits.hold_at(10, later + ForeignCommits::QUIET * 2),
            Hold::Release
        );
    }

    #[test]
    fn our_own_commit_is_not_a_foreign_move() {
        let commits = ForeignCommits::default();
        let t0 = std::time::Instant::now();
        assert_eq!(commits.hold_at(5, t0), Hold::Keep { arm: true });
        // The desktop's backfill moved data_version 5 -> 6 (and 6 -> 7) with its own commits.
        commits.own_move(5, 6);
        commits.own_move(6, 7);
        // The quiet clock still runs from the last foreign move, at t0.
        assert_eq!(
            commits.hold_at(7, t0 + ForeignCommits::QUIET),
            Hold::Release
        );
        // A commit it cannot place (pre is not what was seen) stays conservative.
        let commits = ForeignCommits::default();
        assert_eq!(commits.hold_at(5, t0), Hold::Keep { arm: true });
        commits.own_move(9, 10);
        assert_eq!(
            commits.hold_at(10, t0 + ForeignCommits::QUIET / 2),
            Hold::Keep { arm: false }
        );
    }

    #[test]
    fn a_trickle_that_never_goes_quiet_is_given_up_on_after_the_hold_limit() {
        let commits = ForeignCommits::default();
        let start = std::time::Instant::now();
        let step = ForeignCommits::QUIET / 2;
        let mut at = start;
        // A commit every half QUIET: never quiet, held until MAX_HOLD, released exactly then.
        let mut dv = 0;
        while at.saturating_duration_since(start) < ForeignCommits::MAX_HOLD {
            dv += 1;
            assert!(commits.holds_at(dv, at), "held at {:?}", at - start);
            at += step;
        }
        dv += 1;
        assert!(!commits.holds_at(dv, at), "released at the hold limit");
        // A quiet moment releases at once.
        assert!(commits.holds_at(dv + 1, at));
        assert!(!commits.holds_at(dv + 1, at + ForeignCommits::QUIET));
    }

    /// Seeds tags, ratings, favourites and an unsorted WebP item for the search DSL tests.
    fn seed_dsl_library(tag: &str) -> (LiveLibrary, PathBuf) {
        let (lib, dir) = seeded_library(tag);
        {
            let db = lib.db.lock().unwrap();
            db.conn()
                .execute_batch(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height,
                                        created_at_ms, modified_at_ms)
                     VALUES (8, 'EAGLE00000008', 'sunset beach', 'webp', 'image', 10, 4, 3, 8, 8);
                     INSERT INTO tags (id, name) VALUES (1, 'Vermilion'), (2, 'blur');
                     INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (1, 1, 0, 't', 0), (2, 1, 0, 't', 0), (3, 1, 0, 't', 0),
                            (8, 1, 0, 't', 0), (2, 2, 0, 't', 0), (4, 2, 1, 'ai', 0);
                     UPDATE items SET tags_text = 'vermilion' WHERE id IN (1, 2, 3, 8);
                     UPDATE items SET ext = 'webp' WHERE id IN (1, 2);
                     UPDATE items SET rating = 4, favourite = 1 WHERE id IN (1, 8);
                     UPDATE items SET rating = 5, favourite = 1 WHERE id = 2;
                     UPDATE items SET rating = 5 WHERE id = 3;
                     UPDATE items SET rating = 2 WHERE id = 4;",
                )
                .expect("seed dsl");
        }
        (lib, dir)
    }

    fn dsl_ids(lib: &LiveLibrary, search: &str) -> Vec<u32> {
        let mut q = base_query(None, true);
        q.search = search.to_string();
        let snap = snapshot_ids(lib, &q);
        let first: Vec<u32> = lib
            .query_first_page(&q, 100, None)
            .expect("first page")
            .items
            .iter()
            .map(|i| i.id.0)
            .collect();
        assert_eq!(first, snap, "first page and snapshot agree for {search:?}");
        snap
    }

    /// The live query each sidebar smart-view row builds (`sidebar.rs::open_*`).
    fn sidebar_views() -> Vec<(&'static str, LiveQuery)> {
        let mut base = base_query(None, true);
        base.sort_dir = SortDir::Desc;
        let view = |edit: &dyn Fn(&mut LiveQuery)| {
            let mut q = base.clone();
            edit(&mut q);
            q
        };
        vec![
            ("all", view(&|_| {})),
            ("recent", view(&|q| q.sort_key = SortKey::ModifiedAt)),
            (
                "unsorted",
                view(&|q| {
                    q.unsorted_only = true;
                    q.sort_key = SortKey::ManualFolderOrder;
                }),
            ),
            ("favorites", view(&|q| q.filter.favourite_only = true)),
            ("untagged", view(&|q| q.untagged_only = true)),
            ("trash", view(&|q| q.trash_view = true)),
        ]
    }

    /// Runs `query` through SQLite only (the catalog is set aside for the call).
    fn sql_snapshot_ids(lib: &LiveLibrary, query: &LiveQuery) -> Vec<u32> {
        let cat = lib.catalog.write().unwrap().take();
        let ids = snapshot_ids(lib, query);
        *lib.catalog.write().unwrap() = cat;
        ids
    }

    fn sync_view(lib: &LiveLibrary, view: &str) -> Vec<u32> {
        let (_, q) = sidebar_views()
            .into_iter()
            .find(|(name, _)| *name == view)
            .expect("view");
        lib.try_fast_snapshot_sync(&q).expect(view).ids.clone()
    }

    #[test]
    fn every_sidebar_smart_view_is_served_instantly_from_the_warm_catalog() {
        let (lib, dir) = seed_dsl_library("smartviews");
        install_catalog(&lib);
        // A mutation through the library re-warms every default smart view (inline in tests).
        lib.batch_move_to_trash(&[ItemId(5)], 1).expect("trash");
        lib.with_fresh_catalog(|cat| {
            for key in crate::fast_catalog::DEFAULT_SMART_VIEW_KEYS {
                assert!(cat.has_cached_smart_view(key), "{key:?} warm");
            }
        })
        .expect("catalog fresh after an in-place edit");

        for (name, q) in sidebar_views() {
            let a = lib.try_fast_snapshot_sync(&q).expect(name);
            let b = lib.try_fast_snapshot_sync(&q).expect(name);
            assert!(Arc::ptr_eq(&a, &b), "{name}: cached Arc, no rebuild");
            let worker = lib.query_snapshot_arc(&q, None).expect(name);
            assert!(
                Arc::ptr_eq(&a, &worker),
                "{name}: async worker shares the cache"
            );
            assert_eq!(
                a.ids,
                sql_snapshot_ids(&lib, &q),
                "{name}: catalog matches SQL"
            );
            assert!(!a.ids.is_empty() || name == "unsorted", "{name} seeded");
        }
        assert_eq!(sync_view(&lib, "unsorted"), vec![8]);
        assert_eq!(sync_view(&lib, "trash"), vec![5]);

        // Edits never leave a stale smart view behind.
        lib.batch_set_favourite(&[ItemId(4)], true).expect("fav");
        assert_eq!(sync_view(&lib, "favorites"), vec![8, 4, 2, 1]);
        lib.restore_from_trash(&[ItemId(5)]).expect("restore");
        assert!(sync_view(&lib, "trash").is_empty());
        assert!(sync_view(&lib, "all").contains(&5));
        assert!(sync_view(&lib, "untagged").contains(&6));
        lib.batch_add_tag(&[ItemId(6)], "fresh", 2).expect("tag");
        assert!(!sync_view(&lib, "untagged").contains(&6));
        lib.move_items_to_folder(&[ItemId(8)], None, FolderId(1))
            .expect("file");
        assert!(sync_view(&lib, "unsorted").is_empty());
        for (name, q) in sidebar_views() {
            let mut fast = lib.try_fast_snapshot_sync(&q).expect(name).ids.clone();
            let mut sql = sql_snapshot_ids(&lib, &q);
            if name == "recent" {
                // SQL bumps `modified_at_ms` on these edits but the catalog helpers get no
                // stamp, so only Recent's membership (not its order) is comparable here.
                fast.sort_unstable();
                sql.sort_unstable();
            }
            assert_eq!(fast, sql, "{name} after edits");
        }

        // Moving between folders patches both memberships and keeps smart views warm.
        lib.move_items_to_folder(&[ItemId(8)], Some(FolderId(1)), FolderId(2))
            .expect("move");
        let (_, all) = sidebar_views().remove(0);
        assert_eq!(sync_view(&lib, "all"), sql_snapshot_ids(&lib, &all));
        for folder in [1, 2] {
            let query = base_query(Some(folder), false);
            let ids = snapshot_ids(&lib, &query);
            assert_eq!(ids.contains(&8), folder == 2);
            assert_eq!(ids, sql_snapshot_ids(&lib, &query));
        }
        assert!(sync_view(&lib, "unsorted").is_empty());

        // An import writes outside `with_catalog_mut`: the stale catalog never answers.
        seed_many_items(&lib, 3);
        assert!(
            lib.try_fast_snapshot_sync(&all).is_none(),
            "stale catalog bypassed"
        );
        install_catalog(&lib);
        let fresh = lib.try_fast_snapshot_sync(&all).expect("rebuilt");
        assert_eq!(&fresh.ids[..3], &[1_002, 1_001, 1_000]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compute_reordered_ids_moves_single_and_multi_items_before_target() {
        let ids = |xs: &[u32]| xs.iter().copied().map(ItemId).collect::<Vec<_>>();
        assert_eq!(
            compute_reordered_ids(&ids(&[1, 2, 3, 4]), &ids(&[4]), ItemId(2)),
            Some(ids(&[1, 4, 2, 3]))
        );
        assert_eq!(
            compute_reordered_ids(&ids(&[1, 2, 3, 4]), &ids(&[3, 4]), ItemId(1)),
            Some(ids(&[3, 4, 1, 2]))
        );
        // End-of-folder drop via FolderDropSide::After on final tile.
        assert_eq!(
            compute_reordered_ids_at(
                &ids(&[1, 2, 3, 4]),
                &ids(&[1, 2]),
                ItemId(4),
                FolderDropSide::After,
            ),
            Some(ids(&[3, 4, 1, 2]))
        );
        // Already immediately before/after target -> no-op.
        assert_eq!(
            compute_reordered_ids(&ids(&[1, 2, 3]), &ids(&[1]), ItemId(2)),
            None
        );
        assert_eq!(
            compute_reordered_ids_at(
                &ids(&[1, 2, 3]),
                &ids(&[3]),
                ItemId(2),
                FolderDropSide::After,
            ),
            None
        );
        // Target inside moved set -> no-op.
        assert_eq!(
            compute_reordered_ids(&ids(&[1, 2, 3]), &ids(&[2]), ItemId(2)),
            None
        );

        // Minimal SQLite position updates: moving 1 item to the tail of a 500-item folder
        // updates only 1 row instead of rewriting all 500 rows.
        let current: Vec<(ItemId, i64)> = (1..=500).map(|n| (ItemId(n), n as i64)).collect();
        let current_ids: Vec<ItemId> = current.iter().map(|(id, _)| *id).collect();
        let tail_drop = compute_reordered_ids_at(
            &current_ids,
            &[ItemId(1)],
            ItemId(500),
            FolderDropSide::After,
        )
        .unwrap();
        let diff = compute_minimal_position_updates(&current, &tail_drop);
        assert_eq!(diff.after.len(), 1);
        assert_eq!(diff.after[0].0, ItemId(1));
        assert!(diff.after[0].1 > 500);
    }

    #[test]
    fn manual_order_stays_in_sql_only_for_direct_folder_views() {
        let (lib, dir) = seeded_library("manualorder");
        install_catalog(&lib);
        let mut q = base_query(Some(9), false);
        q.sort_key = SortKey::ManualFolderOrder;
        assert!(
            lib.try_fast_snapshot_sync(&q).is_none(),
            "position order lives in SQL"
        );
        q.include_subfolders = true;
        let fast = lib
            .try_fast_snapshot_sync(&q)
            .expect("recursive manual order");
        assert_eq!(fast.ids, sql_snapshot_ids(&lib, &q));
        // `sort:` in the search box never overrides manual order (SQL and catalog agree).
        q.search = "sort:name".into();
        assert_eq!(
            lib.try_fast_snapshot_sync(&q).expect("dsl").ids,
            sql_snapshot_ids(&lib, &q)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn search_dsl_operators_filter_in_sql_and_in_the_fast_catalog() {
        let (lib, dir) = seed_dsl_library("dsl");
        let cases: &[(&str, &[u32])] = &[
            (
                "tag:vermilion -tag:blur ext:webp rating:>=4 is:fav",
                &[1, 8],
            ),
            ("#Vermilion", &[1, 2, 3, 8]),
            ("-#vermilion", &[4, 5, 6, 7]),
            ("-tag:blur", &[1, 3, 4, 5, 6, 7, 8]),
            ("tag:nonexistent", &[]),
            ("-tag:nonexistent kind:video", &[6]),
            ("ext:WEBP is:unsorted", &[8]),
            ("rating:<=4 tag:vermilion", &[1, 8]),
            ("rating:>4", &[2, 3]),
            ("rating:=2", &[4]),
            ("is:untagged", &[4, 5, 6, 7]),
            ("is:favourite", &[1, 2, 8]),
            ("folder:e", &[3, 4, 5]),
            ("folder:nowhere", &[]),
            ("tag:vermilion sunset", &[8]),
            ("ext:jpeg", &[]),
            ("ext:png", &[3, 4]),
            ("sort:newest #vermilion", &[8, 3, 2, 1]),
            ("sort:rating tag:vermilion", &[3, 2, 8, 1]),
        ];
        // Warm-up path: SQLite only.
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        for (search, want) in cases {
            assert_eq!(dsl_ids(&lib, search), *want, "sql: {search}");
        }
        // Warm path: the in-memory catalog must give identical answers.
        install_catalog(&lib);
        for (search, want) in cases {
            assert_eq!(dsl_ids(&lib, search), *want, "catalog: {search}");
            let mut q = base_query(None, true);
            q.search = search.to_string();
            if crate::fast_catalog::search_free_text(search)
                .chars()
                .count()
                < 3
            {
                let sync = lib.try_fast_snapshot_sync(&q).expect("sync snapshot");
                assert_eq!(sync.ids, *want, "sync: {search}");
            }
        }
        // Plain text without operators still searches exactly as before.
        assert_eq!(dsl_ids(&lib, "sunset"), vec![8]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Both back ends (SQL warm-up fallback, in-RAM catalog) must give the same ids, in order.
    fn both_backends(lib: &LiveLibrary, query: &LiveQuery) -> Vec<u32> {
        let sql = {
            assert!(lib.with_fresh_catalog(|_| ()).is_none(), "SQL path");
            snapshot_ids(lib, query)
        };
        let first_sql: Vec<u32> = lib
            .query_first_page(query, 100, None)
            .expect("first page")
            .items
            .iter()
            .map(|i| i.id.0)
            .collect();
        assert_eq!(first_sql, sql, "sql first page vs snapshot");
        install_catalog(lib);
        let cat = snapshot_ids(lib, query);
        let first_cat: Vec<u32> = lib
            .query_first_page(query, 100, None)
            .expect("first page")
            .items
            .iter()
            .map(|i| i.id.0)
            .collect();
        assert_eq!(first_cat, cat, "catalog first page vs snapshot");
        assert_eq!(sql, cat, "sql and catalog agree for {:?}", query.extra);
        // Drop the catalog again so the next call exercises SQL first.
        *lib.catalog.write().unwrap() = None;
        sql
    }

    #[test]
    fn extra_predicates_agree_between_sql_and_the_fast_catalog() {
        use crate::filters::{
            CustomColor, ExtraQuery, RatioFilter, SearchScope, SimilarSet, Span, TimeFilter,
            TimePreset,
        };
        let (lib, dir) = seeded_library("extra");
        {
            let db = lib.db.lock().unwrap();
            db.conn()
                .execute_batch(
                    "UPDATE items SET duration_ms = 5000 WHERE id = 6;
                     UPDATE items SET url = 'https://example.com/a' WHERE id IN (3, 4);
                     UPDATE items SET annotation = 'blue sky' WHERE id = 2;
                     UPDATE items SET rating = 3 WHERE id IN (1, 2);
                     INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                     VALUES (3, 0, 255, 0, 0, 0.9, 90);",
                )
                .expect("seed extras");
        }
        let run = |extra: ExtraQuery| {
            both_backends(
                &lib,
                &LiveQuery {
                    extra,
                    ..base_query(None, true)
                },
            )
        };
        let with = |f: &dyn Fn(&mut ExtraQuery)| {
            let mut e = ExtraQuery::default();
            f(&mut e);
            run(e)
        };
        assert_eq!(with(&|e| e.size_bytes.min = Some(500)), vec![3, 4, 5, 6, 7]);
        assert_eq!(with(&|e| e.size_bytes.max = Some(100)), vec![1, 2]);
        assert_eq!(with(&|e| e.width.min = Some(20)), vec![3, 4, 6]);
        assert_eq!(
            with(&|e| e.height = Span {
                min: Some(36),
                max: Some(36)
            }),
            vec![6]
        );
        assert_eq!(with(&|e| e.duration_ms.min = Some(1_000)), vec![6]);
        assert_eq!(
            with(&|e| e.duration_ms.max = Some(1_000)),
            Vec::<u32>::new(),
            "no duration, no match"
        );
        assert_eq!(
            with(&|e| e.ratio = Some(RatioFilter {
                min: Some(1.5),
                max: None
            })),
            vec![6]
        );
        assert_eq!(
            with(&|e| e.ratio = Some(RatioFilter::panorama())),
            Vec::<u32>::new()
        );
        assert_eq!(
            with(&|e| e.added = Some(TimeFilter {
                preset: TimePreset::Custom,
                from_ms: Some(2),
                to_ms: Some(5)
            })),
            vec![2, 3, 4]
        );
        assert_eq!(
            with(&|e| e.modified = Some(TimeFilter {
                preset: TimePreset::Custom,
                from_ms: Some(6),
                to_ms: None
            })),
            vec![6, 7]
        );
        assert_eq!(with(&|e| e.rating_set = 1 << 3), vec![1, 2]);
        assert_eq!(
            with(&|e| e.rating_set = 1),
            vec![3, 4, 5, 6, 7],
            "bit 0 is unrated"
        );
        assert_eq!(with(&|e| e.has_url = Some(true)), vec![3, 4]);
        assert_eq!(with(&|e| e.has_url = Some(false)), vec![1, 2, 5, 6, 7]);
        assert_eq!(with(&|e| e.has_note = Some(true)), vec![2]);
        assert_eq!(with(&|e| e.url_text = "example".into()), vec![3, 4]);
        assert_eq!(
            with(&|e| e.url_text = "ex".into()),
            vec![3, 4],
            "short text uses LIKE"
        );
        assert_eq!(with(&|e| e.url_text = "nope".into()), Vec::<u32>::new());
        assert_eq!(with(&|e| e.note_text = "blue".into()), vec![2]);
        assert_eq!(
            with(&|e| e.folders = vec![FolderId(6)]),
            vec![3, 4, 5],
            "folder and its subfolders"
        );
        assert_eq!(
            with(&|e| e.custom_color = Some(CustomColor {
                r: 255,
                g: 0,
                b: 0,
                tolerance: 0
            })),
            vec![3]
        );
        assert_eq!(
            with(&|e| {
                e.size_bytes.min = Some(100);
                e.width.min = Some(10);
                e.rating_set = 1 << 3;
            }),
            vec![1, 2],
            "predicates combine with AND"
        );
        // Image-search results come back best match first and still honour other filters.
        let ranked = |ids: &[u32]| SimilarSet {
            ids: Arc::new(ids.to_vec()),
            token: 1,
            label: "x".into(),
        };
        assert_eq!(
            with(&|e| e.similar = Some(ranked(&[5, 3, 1]))),
            vec![5, 3, 1]
        );
        assert_eq!(
            with(&|e| {
                e.similar = Some(ranked(&[5, 3, 1]));
                e.size_bytes.max = Some(500);
            }),
            vec![3, 1]
        );
        assert_eq!(with(&|e| e.similar = Some(ranked(&[]))), Vec::<u32>::new());
        // Search scope: the same text finds different things in different fields.
        let scoped = |search: &str, scope: SearchScope| {
            let e = ExtraQuery {
                scope,
                ..ExtraQuery::default()
            };
            both_backends(
                &lib,
                &LiveQuery {
                    search: search.into(),
                    extra: e,
                    ..base_query(None, true)
                },
            )
        };
        let only = |f: crate::filters::ScopeField| {
            let mut s = SearchScope {
                name: false,
                tags: false,
                url: false,
                notes: false,
                ocr_text: false,
                ..SearchScope::default()
            };
            s.set(f, true);
            s
        };
        use crate::filters::ScopeField as F;
        assert_eq!(
            scoped("item", SearchScope::default()).len(),
            7,
            "default scope: names"
        );
        assert_eq!(
            scoped("example", SearchScope::default()),
            vec![3, 4],
            "default scope includes URLs"
        );
        assert_eq!(scoped("example", only(F::Name)), Vec::<u32>::new());
        assert_eq!(scoped("example", only(F::Url)), vec![3, 4]);
        assert_eq!(scoped("blue", only(F::Notes)), vec![2]);
        assert_eq!(scoped("blue", only(F::Url)), Vec::<u32>::new());
        assert_eq!(scoped("item3", only(F::Name)), vec![3]);
        assert_eq!(scoped("jpg", only(F::Extension)), vec![1, 2]);
        assert_eq!(
            scoped(".jpg", only(F::Extension)),
            vec![1, 2],
            "a leading dot is ignored on both paths"
        );
        assert_eq!(
            scoped(".", only(F::Extension)),
            Vec::<u32>::new(),
            "a lone dot names no extension"
        );
        assert_eq!(scoped("png", only(F::Name)), Vec::<u32>::new());
        assert_eq!(scoped("sib", only(F::FolderName)), vec![6, 7]);
        assert_eq!(scoped("sib", only(F::Name)), Vec::<u32>::new());
        assert_eq!(
            scoped("ex", only(F::Notes)),
            Vec::<u32>::new(),
            "under three characters URL / notes cannot match"
        );
        let mut both = only(F::Name);
        both.set(F::Url, true);
        assert_eq!(scoped("example", both), vec![3, 4]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The SQL fallback and the fast catalog must read `item_palettes` the same way on an
    /// adopted Eagle library: percentage ratios (`60.0`), placeholder bins with black RGB, wrong
    /// stored bins with real RGB, and significant swatches that are not the dominant one.
    #[test]
    fn colour_filters_agree_on_adopted_eagle_palettes() {
        use crate::filters::{CustomColor, ExtraQuery};
        let (lib, dir) = seeded_library("adopted-colours");
        {
            let db = lib.db.lock().unwrap();
            db.conn()
                .execute_batch(
                    "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin) VALUES
                     -- 1: dominant red, percentage ratio, wrong stored bin (the old parser's 0)
                     (1, 0, 255, 0, 0, 60.0, 0),
                     -- 2: dominant blue + a 30% red swatch (rank 1)
                     (2, 0, 30, 100, 240, 50.0, 0), (2, 1, 255, 0, 0, 30.0, 0),
                     -- 3: dominant blue + a 5% red swatch: far below the 10% cut-off
                     (3, 0, 30, 100, 240, 90.0, 0), (3, 1, 255, 0, 0, 5.0, 90),
                     -- 4: placeholder swatch: black RGB but a real stored bin (red's, 90)
                     (4, 0, 0, 0, 0, 0.9, 90),
                     -- 5: fraction ratios: a 5% red swatch must not count either
                     (5, 0, 30, 100, 240, 0.9, 0), (5, 1, 255, 0, 0, 0.05, 90),
                     -- 6: true black with the old parser's bin 0
                     (6, 0, 0, 0, 0, 0.8, 0),
                     -- 7: placeholder swatch carrying black's own bin (18)
                     (7, 0, 0, 0, 0, 0.8, 18);",
                )
                .expect("seed palettes");
        }
        let check = |lib: &LiveLibrary| {
            let run = |extra: ExtraQuery, color| {
                let mut ids = both_backends(
                    lib,
                    &LiveQuery {
                        extra,
                        color,
                        ..base_query(None, true)
                    },
                );
                ids.sort_unstable();
                ids
            };
            let custom = |r, g, b| ExtraQuery {
                custom_color: Some(CustomColor {
                    r,
                    g,
                    b,
                    tolerance: 0,
                }),
                ..ExtraQuery::default()
            };
            // Red: dominant (1), a real 30% second swatch (2), the placeholder's stored bin (4).
            // Not the 5% swatches (3, 5).
            assert_eq!(run(custom(255, 0, 0), None), vec![1, 2, 4]);
            // Black: true black (6) and a placeholder that stores black's bin (7); the red
            // placeholder (4) does not turn black just because its RGB is zeroed.
            assert_eq!(run(custom(0, 0, 0), None), vec![6, 7]);
            // The hue buckets follow the same rules.
            assert_eq!(
                run(ExtraQuery::default(), Some(ColorFilterBucket::Red)),
                vec![1, 2, 4]
            );
            assert_eq!(
                run(ExtraQuery::default(), Some(ColorFilterBucket::Monochrome)),
                vec![6, 7]
            );
            // So does a palette swatch clicked in the inspector (exact bins).
            let swatch = |bin: u8| {
                let mut q = base_query(None, true);
                q.filter.oklab_bins = vec![bin];
                let mut ids = both_backends(lib, &q);
                ids.sort_unstable();
                ids
            };
            assert_eq!(swatch(90), vec![1, 2, 4]);
            assert_eq!(swatch(18), vec![6, 7]);
        };
        // Before the background backfill: every row still reads the slow, RGB-computing way.
        check(&lib);
        let unfilled = |lib: &LiveLibrary| -> i64 {
            lib.db
                .lock()
                .unwrap()
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM item_palettes WHERE exact_bin IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(unfilled(&lib), 10);
        // Filled in small batches; the answers do not change, now served by the indexes.
        assert_eq!(lib.backfill_palette_keys(5).unwrap(), 5);
        check(&lib);
        assert_eq!(lib.backfill_palette_keys(100).unwrap(), 5);
        assert_eq!(lib.backfill_palette_keys(100).unwrap(), 0);
        assert_eq!(unfilled(&lib), 0);
        check(&lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The colour filters' SQL must reach `item_palettes` through its indexes (never a scan of
    /// the whole table): a library has millions of swatch rows.
    #[test]
    fn colour_filter_sql_reads_the_palette_table_through_its_indexes() {
        let (lib, dir) = seeded_library("colour-plans");
        let plan_of = |predicate: String| -> Vec<String> {
            let db = lib.db.lock().unwrap();
            let sql = format!("EXPLAIN QUERY PLAN SELECT i.id FROM items i WHERE {predicate}");
            let mut stmt = db.conn().prepare(&sql).expect("plan");
            stmt.query_map([1, 2], |r| r.get::<_, String>(3))
                .expect("rows")
                .flatten()
                .collect()
        };
        let in_bins = "?1, ?2";
        for (what, predicate) in [
            ("custom colour / swatch bins", swatch_in_bins_sql(in_bins)),
            (
                "hue bucket",
                swatch_in_bucket_sql("COALESCE(cp.oklab_bin, 0) IN (?1)", 2),
            ),
        ] {
            let plan = plan_of(predicate);
            let scanned: Vec<&String> = plan
                .iter()
                .filter(|line| line.starts_with("SCAN") && line.contains("cp"))
                .collect();
            assert!(
                scanned.is_empty(),
                "{what} scans the palette table: {plan:#?}"
            );
            assert!(
                plan.iter().any(|l| l.contains("item_palettes_")),
                "{what} reads no palette index: {plan:#?}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The warm-up race: `resolve_extra_hits` saw a cold catalog and skipped the URL / note
    /// lookup, then the catalog turned fresh before the catalog call. A query with a keyword but
    /// no resolved hits must never be answered from the catalog (which holds no URL / note text
    /// and would say "nothing matches", to be cached until the next write).
    #[test]
    fn a_keyword_query_without_resolved_hits_never_goes_to_the_catalog() {
        use crate::filters::ExtraQuery;
        let (lib, dir) = seeded_library("hits-race");
        {
            let db = lib.db.lock().unwrap();
            db.conn()
                .execute_batch("UPDATE items SET url = 'https://example.com/a' WHERE id IN (3, 4);")
                .expect("seed urls");
        }
        install_catalog(&lib);
        let query = LiveQuery {
            extra: ExtraQuery {
                url_text: "example".into(),
                ..ExtraQuery::default()
            },
            ..base_query(None, true)
        };
        assert!(
            LiveLibrary::unresolved_text_hits(&query),
            "keyword without hits"
        );
        // What the race used to do: ask the warm catalog with the hits missing -> empty.
        let raw = lib
            .with_fresh_catalog(|cat| cat.query_snapshot(&query, None).ids.to_vec())
            .unwrap();
        assert!(
            raw.is_empty(),
            "the catalog alone cannot answer a URL keyword"
        );
        // The library never lets that answer through: it resolves the hits (or uses SQL).
        let mut got = lib.query_snapshot(&query, None).unwrap().ids.to_vec();
        got.sort_unstable();
        assert_eq!(got, vec![3, 4]);
        let mut resolved = query.clone();
        resolved.extra.hits.url = Some(Arc::new(vec![3, 4]));
        assert!(!LiveLibrary::unresolved_text_hits(&resolved));
        assert!(!LiveLibrary::unresolved_text_hits(&base_query(None, true)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Panoramas wider than 65,535 px are stored scaled in the catalog's layout dimensions; the
    /// width / height filters must still see the real pixel size, like SQL does.
    #[test]
    fn huge_pixel_sizes_filter_the_same_in_the_catalog_and_sql() {
        use crate::filters::{ExtraQuery, Span};
        let (lib, dir) = seeded_library("huge-dims");
        {
            let db = lib.db.lock().unwrap();
            db.conn()
                .execute_batch("UPDATE items SET width = 80000, height = 4000 WHERE id = 1;")
                .expect("seed");
        }
        let run = |extra: ExtraQuery| {
            let mut ids = both_backends(
                &lib,
                &LiveQuery {
                    extra,
                    ..base_query(None, true)
                },
            );
            ids.sort_unstable();
            ids
        };
        let width = |min: Option<u32>, max: Option<u32>| ExtraQuery {
            width: Span { min, max },
            ..ExtraQuery::default()
        };
        assert_eq!(
            run(width(Some(70_000), None)),
            vec![1],
            "min-width above the u16 range"
        );
        assert_eq!(run(width(Some(80_000), Some(80_000))), vec![1], "exact");
        assert!(
            !run(width(None, Some(65_535))).contains(&1),
            "max-width below the real size"
        );
        let tall = ExtraQuery {
            height: Span {
                min: Some(4_000),
                max: Some(4_000),
            },
            ..ExtraQuery::default()
        };
        assert_eq!(run(tall), vec![1], "the shorter side is real too");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn color_filter_uses_palette_bins() {
        let (lib, dir) = seeded_library("color");
        {
            let db = lib.db.lock().unwrap();
            // item 3: dominant pure red (bin 90); item 4: black (bin 18).
            db.conn()
                .execute(
                    "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                     VALUES (3, 0, 255, 0, 0, 0.9, 90), (4, 0, 0, 0, 0, 0.9, 18)",
                    [],
                )
                .unwrap();
        }
        let run = |bucket| {
            let query = LiveQuery {
                color: Some(bucket),
                ..base_query(None, true)
            };
            lib.query_first_page(&query, 100, None).unwrap()
        };
        assert_eq!(ids(&run(ColorFilterBucket::Red)), vec![3]);
        assert_eq!(ids(&run(ColorFilterBucket::Monochrome)), vec![4]);
        assert!(run(ColorFilterBucket::Blue).items.is_empty());
        for bucket in ColorFilterBucket::ALL {
            assert!(!bins_for_color(bucket).is_empty(), "{bucket:?} has bins");
        }
        // Reference bins from `phoenix_media::palette` tests: black 18, white 114, red 90,
        // green 102, blue 44.
        assert!(bins_for_color(ColorFilterBucket::Monochrome).contains(&18));
        assert!(bins_for_color(ColorFilterBucket::Monochrome).contains(&114));
        assert!(bins_for_color(ColorFilterBucket::Red).contains(&90));
        assert!(bins_for_color(ColorFilterBucket::Green).contains(&102));
        assert!(bins_for_color(ColorFilterBucket::Blue).contains(&44));
        assert!(!bins_for_color(ColorFilterBucket::Red).contains(&18));
        let mut seen = HashSet::new();
        for bucket in ColorFilterBucket::ALL {
            for bin in bins_for_color(bucket) {
                assert!(seen.insert(bin), "bin {bin} belongs to exactly one bucket");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn subfolder_listing_and_covers_fall_back_to_descendants() {
        let (lib, dir) = seeded_library("covers");
        assert_eq!(
            lib.direct_subfolders(Some(FolderId(2))),
            vec![FolderId(3), FolderId(8), FolderId(9)]
        );
        assert_eq!(lib.direct_subfolders(None), vec![FolderId(1)]);
        // Thumbnails for items 6 (Sib1) and 2 (B): `<name>_thumbnail.png` in the info dir.
        let root = lib.library_root.clone().unwrap();
        for (eagle, name) in [("EAGLE00000006", "item6"), ("EAGLE00000002", "item2")] {
            let info = root.join("images").join(format!("{eagle}.info"));
            std::fs::create_dir_all(&info).unwrap();
            std::fs::write(info.join(format!("{name}_thumbnail.png")), b"x").unwrap();
        }
        let covers = lib.folder_covers_batch(&[FolderId(8), FolderId(2), FolderId(1), FolderId(7)]);
        assert!(covers.contains_key(&FolderId(8)), "direct item cover");
        assert!(
            covers.contains_key(&FolderId(2)),
            "parent borrows descendant cover"
        );
        assert!(
            covers.contains_key(&FolderId(1)),
            "root borrows descendant cover"
        );
        assert!(
            !covers.contains_key(&FolderId(7)),
            "no thumbnail on disk, no cover"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn folder_management_is_sqlite_only_and_validated() {
        let (lib, dir) = seeded_library("mgmt");
        let before: Vec<_> = std::fs::read_dir(lib.library_root.as_ref().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        let created = lib.create_folder("  New  ", Some(FolderId(7))).unwrap();
        assert_eq!(created.name, "New");
        assert_eq!(created.parent_id, Some(FolderId(7)));
        assert!(lib.create_folder("", None).is_err());
        assert!(lib.create_folder("x", Some(FolderId(999))).is_err());
        let top = lib.create_folder("Another root", None).unwrap();
        assert_eq!(top.parent_id, None);

        lib.rename_folder(created.id, "Renamed").unwrap();
        assert!(lib.rename_folder(FolderId(999), "x").is_err());
        lib.toggle_folder_pinned(created.id, true).unwrap();
        let b = lib.bootstrap().unwrap();
        let f = b.folders.iter().find(|f| f.id == created.id).unwrap();
        assert_eq!((f.name.as_str(), f.pinned), ("Renamed", true));
        assert!(b.folder_meta[&FolderId(7)].has_children);

        lib.add_items_to_folder(&[ItemId(1), ItemId(2), ItemId(1)], created.id)
            .unwrap();
        assert_eq!(ids(&page(&lib, Some(created.id.0), false)), vec![1, 2]);
        lib.remove_items_from_folder(&[ItemId(1)], created.id)
            .unwrap();
        assert_eq!(ids(&page(&lib, Some(created.id.0), false)), vec![2]);
        assert!(
            lib.add_items_to_folder(&[ItemId(1)], FolderId(999))
                .is_err()
        );
        // Item 1 stays in its original folder.
        assert_eq!(ids(&page(&lib, Some(1), false)), vec![1]);

        let after: Vec<_> = std::fs::read_dir(lib.library_root.as_ref().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            before, after,
            "importing and editing leave the Eagle library directory alone"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn duplicate_members_seek_each_group_even_without_statistics() {
        let db = PhoenixDb::open_in_memory().unwrap();
        let c = db.conn();
        c.execute_batch(
            "INSERT INTO items
            (id,eagle_id,name,ext,kind,size_bytes,width,height,created_at_ms,modified_at_ms)
            VALUES (1,'a','a','JPG','image',9,8,7,5,0),(2,'b','b','jpg','image',9,8,7,4,0);",
        )
        .unwrap();
        for setup in [
            "DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;",
            "ANALYZE;",
        ] {
            c.execute_batch(setup).unwrap();
            for (predicate, key) in [
                (HASH_MEMBERS, "blake3_hash=?"),
                (SIZE_MEMBERS, "size_bytes=? AND width=? AND height=?"),
            ] {
                let sql = format!("EXPLAIN QUERY PLAN {}", member_sql(predicate));
                let mut stmt = c.prepare(&sql).unwrap();
                let mut rows = stmt.raw_query();
                let plan: String = std::iter::from_fn(|| {
                    rows.next().unwrap().map(|r| r.get::<_, String>(3).unwrap())
                })
                .collect();
                assert!(plan.contains(key), "{plan}");
            }
            let rows = member_rows(c, SIZE_MEMBERS, &[&9, &8, &7, &"jpg"]);
            assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [2, 1]);
            assert_eq!((rows[0].4, rows[0].5, rows[0].6, rows[0].7), (9, 8, 7, 4));
        }
    }

    #[test]
    fn size_group_excludes_all_exact_matches_before_limiting_members() {
        let db = PhoenixDb::open_in_memory().unwrap();
        let c = db.conn();
        c.execute_batch(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<53)
             INSERT INTO items(id,eagle_id,name,ext,kind,size_bytes,width,height,created_at_ms,modified_at_ms,blake3_hash)
             SELECT i,printf('ID%d',i),'photo','JPG','image',9,8,7,i,0,
                CASE WHEN i<=51 THEN zeroblob(32) END FROM seq"
        ).unwrap();
        let rows = member_rows(c, SIZE_MEMBERS, &[&9, &8, &7, &"jpg"]);
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [52, 53]);
    }

    #[test]
    fn duplicate_paths_resolve_renamed_pairs_and_image_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let asset = dir.join("photo.jpg");
        let thumb = dir.join("photo_thumbnail.png");
        assert_eq!(duplicate_paths(dir, "photo", "jpg"), (None, None));
        std::fs::write(&asset, b"photo").unwrap();
        assert_eq!(
            duplicate_paths(dir, "photo", "jpg"),
            (Some(asset.clone()), Some(asset.clone()))
        );
        std::fs::write(&thumb, b"thumb").unwrap();
        for name in ["photo", "renamed"] {
            assert_eq!(
                duplicate_paths(dir, name, "jpg"),
                (Some(thumb.clone()), Some(asset.clone()))
            );
        }
    }

    #[test]
    fn duplicate_groups_by_hash_then_size_and_dimensions() {
        let (lib, dir) = seeded_library("dupes");
        let groups = lib.find_duplicate_groups(50);
        assert_eq!(groups.len(), 2, "{groups:?}");
        let hash = groups
            .iter()
            .find(|g| g.reason == DuplicateReason::ExactHash)
            .unwrap();
        let mut hash_ids: Vec<u32> = hash.members.iter().map(|m| m.id.0).collect();
        hash_ids.sort_unstable();
        assert_eq!(hash_ids, vec![1, 2]);
        let size = groups
            .iter()
            .find(|g| g.reason == DuplicateReason::SameSizeAndDimensions)
            .unwrap();
        let mut size_ids: Vec<u32> = size.members.iter().map(|m| m.id.0).collect();
        size_ids.sort_unstable();
        assert_eq!(size_ids, vec![3, 4]);
        assert!(
            size.members
                .iter()
                .all(|m| m.size_bytes == 500 && m.width == 20)
        );
        assert_eq!(lib.find_duplicate_groups(1).len(), 1);
        assert!(lib.find_duplicate_groups(0).is_empty());
        // Trashed items are never reported.
        lib.batch_move_to_trash(&[ItemId(2)], 5).unwrap();
        assert_eq!(lib.find_duplicate_groups(50).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn similar_groups_cluster_by_phash_and_put_the_largest_version_first() {
        let (lib, dir) = seeded_library("similar");
        {
            let db = lib.db.lock().unwrap();
            let c = db.conn();
            // 1 and 2: identical hash; 3 is 2 bits from them (strict); 4 is 5 bits away
            // (balanced only); 7 (a GIF) is far from everything. 6 is a video with a hash that
            // must never be clustered.
            let base: u64 = 0x0F0F_3C3C_A5A5_5A5A;
            for (id, hash) in [
                (1, base),
                (2, base),
                (3, base ^ 0b11),
                (4, base ^ 0b1_1111_0000),
                (6, base),
                (7, !base),
            ] {
                c.execute(
                    "UPDATE items SET phash = ?1 WHERE id = ?2",
                    params![hash as i64, id],
                )
                .unwrap();
            }
            // Item 3 is the biggest version (most pixels).
            c.execute(
                "UPDATE items SET width = 4000, height = 3000 WHERE id = 3",
                [],
            )
            .unwrap();
        }
        let strict = lib.find_similar_groups(phoenix_media::hash::NEAR_DUPLICATE_STRICT, 50);
        assert_eq!(strict.len(), 1, "{strict:?}");
        assert_eq!(strict[0].reason, DuplicateReason::Similar);
        let ids: Vec<u32> = strict[0].members.iter().map(|m| m.id.0).collect();
        assert_eq!(ids, vec![3, 1, 2], "largest first, then by size and id");
        assert_eq!(strict[0].key, "3-1-2");
        assert_eq!(strict[0].members[0].width, 4000);

        let balanced = lib.find_similar_groups(phoenix_media::hash::NEAR_DUPLICATE_BALANCED, 50);
        assert_eq!(balanced.len(), 1);
        let mut ids: Vec<u32> = balanced[0].members.iter().map(|m| m.id.0).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3, 4], "the video never joins");

        assert!(lib.find_similar_groups(10, 0).is_empty());
        // Trashed items leave their group; a group left with one member disappears.
        lib.batch_move_to_trash(&[ItemId(1), ItemId(2)], 5).unwrap();
        assert!(
            lib.find_similar_groups(phoenix_media::hash::NEAR_DUPLICATE_STRICT, 50)
                .is_empty()
        );
        // Identical mode is unchanged by the hashes.
        let exact = lib.find_duplicate_groups(50);
        assert!(exact.iter().all(|g| g.reason != DuplicateReason::Similar));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn similar_groups_find_a_resized_recompressed_copy_imported_through_ingest() {
        // End to end: two real imports (the original and a smaller, recompressed copy) get
        // their pHash on ingest and land in one Similar group; an unrelated image does not.
        let (lib, dir) = seeded_library("similar-import");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let photo = |w: u32, h: u32, phase: f32| {
            image::RgbImage::from_fn(w, h, |x, y| {
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let wave = ((u * 9.0 + phase).sin() * (v * 7.0 - phase).cos() + 1.0) * 0.5;
                let blob = (1.0 - ((u - 0.3).powi(2) + (v - 0.6).powi(2)).sqrt() * 3.0).max(0.0);
                image::Rgb([
                    (wave * 200.0 + blob * 55.0) as u8,
                    (v * 180.0 + blob * 60.0) as u8,
                    ((1.0 - wave) * 160.0 + u * 90.0) as u8,
                ])
            })
        };
        let original = photo(1600, 1200, 0.0);
        original.save(src.join("original.png")).unwrap();
        let small =
            image::imageops::resize(&original, 640, 480, image::imageops::FilterType::Triangle);
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 45)
            .encode_image(&small)
            .unwrap();
        std::fs::write(src.join("copy.jpg"), jpeg).unwrap();
        // A structurally different image: rings around an off-centre point plus diagonal bands.
        image::RgbImage::from_fn(1600, 1200, |x, y| {
            let (u, v) = (x as f32 / 1600.0, y as f32 / 1200.0);
            let r = ((u - 0.75).powi(2) + (v - 0.2).powi(2)).sqrt();
            let rings = ((r * 40.0).sin() + 1.0) * 0.5;
            let bands = (((u + v) * 13.0).cos() + 1.0) * 0.5;
            image::Rgb([
                (rings * 230.0) as u8,
                (bands * 210.0) as u8,
                ((1.0 - rings) * 120.0 + v * 100.0) as u8,
            ])
        })
        .save(src.join("other.png"))
        .unwrap();
        let paths: Vec<PathBuf> = ["original.png", "copy.jpg", "other.png"]
            .iter()
            .map(|name| src.join(name))
            .collect();
        let report = lib.import_files(&paths, None, |_, _| {});
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let hashed: i64 = lib
            .aux()
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE phash IS NOT NULL AND name IN ('original', 'copy', 'other')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hashed, 3, "every import is hashed on ingest");
        let groups = lib.find_similar_groups(phoenix_media::hash::NEAR_DUPLICATE_BALANCED, 50);
        assert_eq!(groups.len(), 1, "{groups:?}");
        let names: Vec<&str> = groups[0].members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["original", "copy"], "largest version first");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn smart_folders_persist_as_json_in_schema_meta() {
        let (lib, dir) = seeded_library("smart");
        assert!(lib.load_smart_folders().is_none(), "never saved");
        let preset = SmartFolderPreset {
            min_rating: Some(4),
            unseen_only: true,
            kinds: vec![MediaKind::Video, MediaKind::Image],
            orientation: Some(OrientationFilter::Landscape),
            color: Some(ColorFilterBucket::Cyan),
            extensions: vec!["mp4".into()],
            ..SmartFolderPreset::new("s1", "Fresh \"clips\"")
        };
        lib.save_smart_folders(std::slice::from_ref(&preset))
            .unwrap();
        let reopened = LiveLibrary::open(&lib.db_path).unwrap();
        let loaded = reopened.load_smart_folders().expect("saved list");
        assert_eq!(loaded.len(), 1);
        let got = &loaded[0];
        assert_eq!(got.name, "Fresh \"clips\"");
        assert_eq!(got.min_rating, Some(4));
        assert!(got.unseen_only && !got.favourites_only);
        assert_eq!(got.kinds, vec![MediaKind::Video, MediaKind::Image]);
        assert_eq!(got.orientation, Some(OrientationFilter::Landscape));
        assert_eq!(got.color, Some(ColorFilterBucket::Cyan));
        assert_eq!(got.extensions, vec!["mp4".to_string()]);
        // Saving an empty list is remembered as "user deleted them all", not "never saved".
        lib.save_smart_folders(&[]).unwrap();
        assert_eq!(lib.load_smart_folders().map(|v| v.len()), Some(0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extension_breakdown_and_batch_mutations() {
        let (lib, dir) = seeded_library("batch");
        let exts = lib.list_extensions();
        assert_eq!(exts[0], ("jpg".to_string(), 2));
        assert_eq!(exts[1], ("png".to_string(), 2));
        assert_eq!(exts.iter().map(|e| e.1).sum::<u32>(), 7);

        let all: Vec<ItemId> = (1..=3).map(ItemId).collect();
        lib.batch_set_rating(&all, 9).unwrap();
        lib.batch_set_favourite(&all, true).unwrap();
        let tag = lib.batch_add_tag(&all, "  batch  ", 10).unwrap();
        lib.batch_add_tag(&all, "batch", 11).unwrap(); // idempotent
        assert!(lib.batch_add_tag(&all, "  ", 1).is_err());
        let p = page(&lib, None, true);
        for item in p.items.iter().filter(|i| i.id.0 <= 3) {
            assert_eq!(
                (item.rating, item.favourite),
                (5, true),
                "rating clamps to 5"
            );
        }
        let (item, _) = lib.get_item_detail(ItemId(2)).unwrap().unwrap();
        assert_eq!(item.tags.len(), 1);
        assert_eq!(item.tags[0].tag_id, tag);
        {
            let db = lib.db.lock().unwrap();
            let text: String = db
                .conn()
                .query_row("SELECT tags_text FROM items WHERE id = 2", [], |r| r.get(0))
                .unwrap();
            assert!(text.contains("batch"));
        }

        lib.batch_move_to_trash(&all, 99).unwrap();
        assert_eq!(snapshot_ids(&lib, &base_query(None, true)).len(), 4);
        lib.restore_from_trash(&[ItemId(1), ItemId(2)]).unwrap();
        assert_eq!(snapshot_ids(&lib, &base_query(None, true)).len(), 6);
        lib.batch_set_rating(&[], 3).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn media_resolution_tolerates_special_names_formats_and_renames() {
        let (lib, dir) = seeded_library("media");
        let root = lib.library_root.clone().unwrap();
        let info = |n: u32| root.join("images").join(format!("EAGLE{n:08}.info"));

        // Item 1: awkward characters and an upper-case extension on disk.
        std::fs::create_dir_all(info(1)).unwrap();
        std::fs::write(info(1).join("item1.JPG"), b"jpg").unwrap();
        // Item 5 (pdf): original only, no rendered thumbnail.
        std::fs::create_dir_all(info(5)).unwrap();
        std::fs::write(info(5).join("item5.pdf"), b"%PDF").unwrap();
        // Item 6 (video): thumbnail sidecar + renamed-in-Phoenix original.
        std::fs::create_dir_all(info(6)).unwrap();
        std::fs::write(info(6).join("clip #1 (ünï).mp4"), b"mp4").unwrap();
        std::fs::write(info(6).join("clip #1 (ünï)_thumbnail.png"), b"png").unwrap();
        std::fs::write(info(6).join("metadata.json"), b"{}").unwrap();
        lib.set_name(ItemId(6), "totally renamed/with slash")
            .unwrap();

        // A case-insensitive volume can resolve the lowercase probe directly.
        // Both paths must actually open the original, including for the thumbnail.
        for path in [
            lib.resolve_original_for_item(ItemId(1)),
            lib.resolve_thumb_for_item(ItemId(1)),
        ] {
            let path = path.expect("resolved JPEG");
            assert_eq!(path.parent(), Some(info(1).as_path()));
            assert!(path.file_name().unwrap().eq_ignore_ascii_case("item1.JPG"));
            assert_eq!(std::fs::read(path).unwrap(), b"jpg");
        }
        assert_eq!(
            lib.resolve_original_for_item(ItemId(5)),
            Some(info(5).join("item5.pdf"))
        );
        assert_eq!(
            lib.resolve_thumb_for_item(ItemId(5)),
            None,
            "PDF gets a badge, not a decode"
        );
        assert_eq!(
            lib.resolve_original_for_item(ItemId(6)),
            Some(info(6).join("clip #1 (ünï).mp4"))
        );
        assert_eq!(
            lib.resolve_thumb_for_item(ItemId(6)),
            Some(info(6).join("clip #1 (ünï)_thumbnail.png"))
        );
        assert_eq!(
            lib.original_asset(ItemId(6)),
            Some(info(6).join("clip #1 (ünï).mp4"))
        );
        std::fs::remove_file(info(6).join("clip #1 (ünï).mp4")).unwrap();
        assert!(
            lib.resolve_original_for_item(ItemId(6)).is_some(),
            "poster still viewable"
        );
        assert_eq!(
            lib.original_asset(ItemId(6)),
            None,
            "file commands never target the poster"
        );
        assert_eq!(
            lib.resolve_original_for_item(ItemId(7)),
            None,
            "missing dir is not an error"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn modified(lib: &LiveLibrary, id: u32) -> i64 {
        let db = lib.db.lock().unwrap();
        db.conn()
            .query_row(
                "SELECT modified_at_ms FROM items WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn every_desktop_write_bumps_item_modified_at() {
        let (lib, dir) = seeded_library("modified");
        let big = 4_000_000_000_000_i64;
        let item = ItemId(1);
        // Seeded rows carry modified_at_ms == id (tiny), so any real stamp is an advance.
        let mut last = modified(&lib, 1);
        let mut check = |what: &str| {
            let now = modified(&lib, 1);
            assert!(
                now > last,
                "{what} must bump modified_at_ms ({last} -> {now})"
            );
            last = now;
        };
        lib.set_rating(item, 3).unwrap();
        check("set_rating");
        std::thread::sleep(std::time::Duration::from_millis(2));
        lib.set_favourite(item, true).unwrap();
        check("set_favourite");
        std::thread::sleep(std::time::Duration::from_millis(2));
        lib.set_seen(item, true).unwrap();
        check("set_seen");
        std::thread::sleep(std::time::Duration::from_millis(2));
        lib.set_name(item, "renamed").unwrap();
        check("set_name");
        std::thread::sleep(std::time::Duration::from_millis(2));
        lib.set_annotation(item, Some("note")).unwrap();
        check("set_annotation");
        std::thread::sleep(std::time::Duration::from_millis(2));
        lib.set_url(item, Some("https://x.test")).unwrap();
        check("set_url");
        let tag = lib.add_tag(item, "mod", big).unwrap();
        assert_eq!(modified(&lib, 1), big, "add_tag");
        lib.remove_tag(item, tag).unwrap();
        let after_remove = modified(&lib, 1);
        assert!(
            after_remove > big,
            "remove_tag must remain visible after a future-dated edit"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
        lib.add_items_to_folder(&[item], FolderId(9)).unwrap();
        let after_add = modified(&lib, 1);
        assert!(after_add > after_remove, "add_items_to_folder");
        std::thread::sleep(std::time::Duration::from_millis(2));
        lib.remove_items_from_folder(&[item], FolderId(9)).unwrap();
        assert!(modified(&lib, 1) > after_add, "remove_items_from_folder");
        // Seeded items 2..3 stay tiny until a batch/trash write touches them.
        assert_eq!(modified(&lib, 2), 2);
        lib.batch_move_to_trash(&[ItemId(2), ItemId(3)], big)
            .unwrap();
        assert_eq!(modified(&lib, 2), modified(&lib, 3));
        assert!(modified(&lib, 2) > 1_000_000_000_000);
        lib.restore_from_trash(&[ItemId(2)]).unwrap();
        assert!(modified(&lib, 2) > 1_000_000_000_000);
        lib.move_to_trash(ItemId(4), big).unwrap();
        assert!(modified(&lib, 4) > modified(&lib, 2));
        lib.batch_set_rating(&[ItemId(5)], 2).unwrap();
        assert!(modified(&lib, 5) > 1_000_000_000_000);
        lib.batch_set_favourite(&[ItemId(6)], true).unwrap();
        assert!(modified(&lib, 6) > 1_000_000_000_000);
        lib.batch_add_tag(&[ItemId(7)], "t", big).unwrap();
        assert!(modified(&lib, 7) > modified(&lib, 6));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn seeded_random_order_is_stable_across_snapshot_and_chunks() {
        let (lib, dir) = seeded_library("random");
        let q = |seed: u64| LiveQuery {
            sort_key: SortKey::Random(seed),
            sort_dir: SortDir::Desc,
            ..base_query(None, true)
        };
        let full = ids(&lib.query_first_page(&q(42), 100, None).unwrap());
        assert_eq!(full.len(), 7);
        assert_eq!(
            full,
            snapshot_ids(&lib, &q(42)),
            "snapshot order == page order"
        );
        assert_eq!(full, snapshot_ids(&lib, &q(42)), "same seed, same order");
        // Chunked hydration returns rows in the snapshot's order, however it is sliced.
        let mut stitched = Vec::new();
        for slice in full.chunks(3) {
            let hydrated = lib.hydrate_ids(slice).unwrap();
            stitched.extend(hydrated.items.iter().flatten().map(|i| i.id.0));
        }
        assert_eq!(stitched, full, "chunks must not reshuffle");
        assert_ne!(
            full,
            snapshot_ids(&lib, &q(1_000_000_007)),
            "different seed reorders"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn snapshot_has_no_limit_and_carries_dimensions() {
        let (lib, dir) = seeded_library("snapshot");
        let snap = lib.query_snapshot(&base_query(None, true), None).unwrap();
        assert_eq!(snap.len(), 7, "the count is ids.len()");
        assert_eq!(snap.dims.len(), 7);
        let first = lib
            .query_first_page(&base_query(None, true), 3, None)
            .unwrap();
        assert_eq!(first.items.len(), 3, "first paint honours its limit");
        assert_eq!(
            ids(&first),
            snap.ids[..3].to_vec(),
            "same order as the snapshot"
        );
        for (index, item) in first.items.iter().enumerate() {
            let expected = crate::item_store::scale_dims(item.width, item.height);
            assert_eq!(snap.dims[index], expected, "dims come from the item row");
        }
        assert_eq!(snap.index_of(ItemId(snap.ids[4])), Some(4));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hydrate_ids_keeps_request_order_and_reports_missing_rows() {
        let (lib, dir) = seeded_library("hydrate");
        let hydrated = lib.hydrate_ids(&[5, 999, 2]).unwrap();
        let got: Vec<Option<u32>> = hydrated
            .items
            .iter()
            .map(|i| i.as_ref().map(|i| i.id.0))
            .collect();
        assert_eq!(got, vec![Some(5), None, Some(2)]);
        assert!(lib.hydrate_ids(&[]).unwrap().items.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_superseded_query_is_abandoned_before_it_runs() {
        let (lib, dir) = seeded_library("cancelled");
        let generation = Arc::new(AtomicU64::new(1));
        let cancel = QueryCancel {
            current: Arc::clone(&generation),
            mine: 1,
        };
        let run = |cancel: &QueryCancel| {
            let query = LiveQuery {
                sort_key: SortKey::Name,
                ..base_query(None, true)
            };
            lib.query_first_page(&query, 240, Some(cancel))
        };
        assert_eq!(run(&cancel).expect("current query runs").items.len(), 7);
        generation.store(2, Ordering::SeqCst);
        assert!(
            run(&cancel).is_err(),
            "a newer query exists: this one gives up"
        );
        assert!(
            lib.query_snapshot(&base_query(None, true), Some(&cancel))
                .is_err(),
            "the full snapshot is abandoned the same way"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn interrupting_stops_a_running_query_without_waiting_for_it_to_finish() {
        let (lib, dir) = seeded_library("interrupt");
        let lib = Arc::new(lib);
        let worker_lib = Arc::clone(&lib);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Never finishes on its own.
            let result = worker_lib.run_interruptible(|conn| {
                conn.query_row(
                    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                     SELECT COUNT(*) FROM c",
                    [],
                    |r| r.get::<_, i64>(0),
                )
            });
            let _ = tx.send(result);
        });
        // Interrupt until the statement notices (a call that lands before the statement starts
        // is a no-op by design).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let result = loop {
            lib.interrupt_running_query();
            match rx.recv_timeout(std::time::Duration::from_millis(25)) {
                Ok(result) => break result,
                Err(_) if std::time::Instant::now() < deadline => {}
                Err(_) => panic!("the running query was never interrupted"),
            }
        };
        match result {
            Err(rusqlite::Error::SqliteFailure(error, _)) => {
                assert_eq!(error.code, rusqlite::ErrorCode::OperationInterrupted);
            }
            other => panic!("expected an interrupt, got {other:?}"),
        }
        // The connection is healthy afterwards, and the flag was cleared.
        assert!(!*lib.query_running.lock().unwrap());
        assert_eq!(page(&lib, None, true).items.len(), 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn interrupting_while_nothing_runs_never_touches_a_write() {
        let (lib, dir) = seeded_library("interrupt-idle");
        for _ in 0..50 {
            lib.interrupt_running_query();
            lib.set_rating(ItemId(1), 3)
                .expect("write after an idle interrupt");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pairing_request_uses_server_json_port_and_bearer_token() {
        use std::net::TcpListener;
        let dir = std::env::temp_dir().join(format!(
            "phoenix-desktop-pair-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(
            dir.join("server.json"),
            format!(r#"{{"lan_enabled":false,"port":{port}}}"#),
        )
        .unwrap();
        std::fs::write(dir.join("mobile.token"), "mobile-tok\n").unwrap();
        std::fs::write(dir.join("rpc.token"), "rpc-tok\n").unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = r#"{"uri":"suzaku://pair?x=1"}"#;
            let resp = if req.contains("Authorization: Bearer rpc-tok\r\n")
                && req.starts_with("GET /api/server/pairing ")
            {
                format!("HTTP/1.0 200 OK\r\n\r\n{body}")
            } else {
                "HTTP/1.0 401 Unauthorized\r\n\r\n".to_string()
            };
            s.write_all(resp.as_bytes()).unwrap();
        });
        assert_eq!(
            fetch_daemon_pairing_from(&dir).as_deref(),
            Some("suzaku://pair?x=1")
        );
        server.join().unwrap();
        let (p, t) = daemon_endpoint(&dir);
        assert_eq!((p, t.as_deref()), (port, Some("rpc-tok")));
        std::fs::remove_file(dir.join("rpc.token")).unwrap();
        assert_eq!(daemon_endpoint(&dir).1.as_deref(), Some("mobile-tok"));
        assert_eq!(daemon_endpoint(&dir.join("missing")), (47120, None));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_config_is_valid_stdio_only_json_even_for_windows_paths() {
        let daemon = Path::new(r"C:\Program Files\Suzaku\suzakud.exe");
        let db = Path::new(r"D:\Libraries\My Set\suzaku.db");
        let dir = Path::new(r#"C:\Users\Ann "A" Lee\AppData\Suzaku"#);
        let raw = mcp_stdio_config(daemon, Some(db), Some(dir));
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("config parses");
        let servers = parsed["mcpServers"].as_object().expect("mcpServers object");
        assert_eq!(servers.len(), 1);
        let server = servers["suzaku"].as_object().expect("suzaku server");
        let mut keys: Vec<&str> = server.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["args", "command"],
            "stdio fields only: no url, headers or env"
        );
        assert_eq!(
            server["command"],
            mcp_daemon_command_for(daemon, crate::MICROSOFT_STORE).as_ref()
        );
        assert_eq!(
            server["args"],
            serde_json::json!([
                "--mcp-stdio",
                "--db",
                db.to_string_lossy(),
                "--data-dir",
                dir.to_string_lossy(),
            ])
        );
        let bare: serde_json::Value = serde_json::from_str(&mcp_stdio_config(
            Path::new("/opt/suzaku/suzakud"),
            None,
            None,
        ))
        .unwrap();
        assert_eq!(
            bare["mcpServers"]["suzaku"]["args"],
            serde_json::json!(["--mcp-stdio"])
        );
    }

    #[test]
    fn mcp_config_uses_execution_alias_for_microsoft_store_builds() {
        let daemon = Path::new(
            r"C:\Program Files\WindowsApps\FriedemannLipphardt.Suzaku_1.1.30.0_x64__abc\suzakud.exe",
        );
        let db = Path::new(r"C:\Users\Ann\AppData\Local\Suzaku\suzaku.db");
        let dir = Path::new(r"C:\Users\Ann\AppData\Local\Suzaku");

        let store_raw = mcp_stdio_config_for(daemon, Some(db), Some(dir), true);
        let store: serde_json::Value = serde_json::from_str(&store_raw).expect("store JSON parses");
        let server = store["mcpServers"]["suzaku"]
            .as_object()
            .expect("suzaku server");
        let mut keys: Vec<&str> = server.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["args", "command"], "stdio fields only: no secrets");
        assert_eq!(server["command"], STORE_DAEMON_EXECUTION_ALIAS);
        assert_eq!(
            server["args"],
            serde_json::json!([
                "--mcp-stdio",
                "--db",
                db.to_string_lossy(),
                "--data-dir",
                dir.to_string_lossy(),
            ])
        );

        let direct_raw = mcp_stdio_config_for(daemon, Some(db), Some(dir), false);
        let direct: serde_json::Value =
            serde_json::from_str(&direct_raw).expect("direct JSON parses");
        assert_eq!(
            direct["mcpServers"]["suzaku"]["command"],
            daemon.to_string_lossy().as_ref()
        );

        #[cfg(all(windows, feature = "microsoft-store"))]
        {
            let built: serde_json::Value =
                serde_json::from_str(&mcp_stdio_config(daemon, Some(db), Some(dir)))
                    .expect("built Store JSON parses");
            assert_eq!(
                built["mcpServers"]["suzaku"]["command"],
                STORE_DAEMON_EXECUTION_ALIAS
            );
        }
    }

    #[test]
    fn daemon_binary_is_found_beside_the_app_only() {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-desktop-daemon-bin-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(if cfg!(windows) {
            "suzaku.exe"
        } else {
            "suzaku"
        });
        assert_eq!(daemon_binary_beside(&exe), None);
        let legacy = dir.join(DAEMON_BINARY_NAMES[1]);
        std::fs::write(&legacy, b"").unwrap();
        assert_eq!(
            daemon_binary_beside(&exe).as_deref(),
            Some(legacy.as_path())
        );
        let current = dir.join(DAEMON_BINARY_NAMES[0]);
        std::fs::write(&current, b"").unwrap();
        assert_eq!(
            daemon_binary_beside(&exe).as_deref(),
            Some(current.as_path()),
            "suzakud wins over the legacy phoenixd name"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_tool_count_parser_needs_a_200_with_a_tool_array() {
        let parse = |raw: &str| {
            phoenix_protocol::loopback::parse_http_response(raw.as_bytes())
                .ok()
                .and_then(|resp| count_tools(&resp))
        };
        let ok = "HTTP/1.0 200 OK\r\ncontent-type: application/json\r\n\r\n\
                  {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{},{},{}]}}";
        assert_eq!(parse(ok), Some(3));
        assert_eq!(parse("HTTP/1.0 401 Unauthorized\r\n\r\n{}"), None);
        assert_eq!(parse("HTTP/1.0 200 OK\r\n\r\n{\"result\":{}}"), None);
        assert_eq!(parse("garbage"), None);
    }

    /// Serves the real daemon router behind a bearer token and counts its tools the way the
    /// desktop's status probe does: the count is the daemon's real tool list, not a constant.
    #[test]
    fn mcp_tool_count_comes_from_the_real_daemon_tool_list() {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-desktop-mcp-count-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let state = phoenixd::state::DaemonState::open_in_memory().expect("daemon");
            let router = phoenixd::http::build_router_with_auth(state, Some("tok".into()));
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap().port()).unwrap();
                let _ = axum::serve(listener, router).await;
            });
        });
        let port = rx.recv().unwrap();
        std::fs::write(dir.join("server.json"), format!(r#"{{"port":{port}}}"#)).unwrap();
        // Without the per-run token the daemon refuses `/mcp`, so there is no count.
        assert_eq!(request_mcp_tool_count(&dir), None);
        std::fs::write(dir.join("rpc.token"), "tok\n").unwrap();
        let expected = phoenixd::mcp::list_mcp_tools().len();
        assert_eq!(request_mcp_tool_count(&dir), Some(expected));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pairing_body_parser_accepts_json_and_bare_uris() {
        assert_eq!(
            parse_pairing_body(r#"{"uri":"suzaku://pair?host=1.2.3.4&token=abc"}"#).as_deref(),
            Some("suzaku://pair?host=1.2.3.4&token=abc")
        );
        assert_eq!(
            parse_pairing_body(r#"{"pairing_url":"http://h/p"}"#).as_deref(),
            Some("http://h/p")
        );
        assert_eq!(
            parse_pairing_body("  suzaku://x  ").as_deref(),
            Some("suzaku://x")
        );
        assert_eq!(parse_pairing_body(r#"{"other":1}"#), None);
        assert_eq!(parse_pairing_body("not a uri"), None);
    }

    #[test]
    fn pairing_info_and_devices_parser_decodes_paired_devices() {
        let info = parse_pairing_info(
            r#"{"status":"success","data":{"lanEnabled":true,"pairingUri":"suzaku://pair?url=http://100.64.0.1:47120&token=abc&name=Desk","urls":["http://100.64.0.1:47120"],"pairedDevices":[{"id":"dev-1","name":"Studio iPhone","platform":"ios","remoteAddr":"100.64.0.12","pairedAtMs":1000,"lastSeenMs":2000}]}}"#,
        );
        assert!(info.lan_enabled);
        let devices = info.paired_devices.expect("pairedDevices parsed");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "dev-1");
        assert_eq!(devices[0].name, "Studio iPhone");
        assert_eq!(devices[0].platform, PairedDevicePlatform::Ios);
        assert_eq!(devices[0].remote_addr.as_deref(), Some("100.64.0.12"));
        assert_eq!(devices[0].paired_at_ms, 1000);
        assert_eq!(devices[0].last_seen_ms, 2000);

        let list = parse_paired_devices_response(
            r#"{"status":"success","data":{"devices":[{"id":"dev-2","name":"Pixel 9","platform":"android","pairedAtMs":3000,"lastSeenMs":4000}]}}"#,
        )
        .expect("devices response");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "dev-2");
        assert_eq!(list[0].platform, PairedDevicePlatform::Android);
    }

    #[test]
    fn hydrate_ids_does_not_block_while_query_conn_is_locked() {
        let dir =
            std::env::temp_dir().join(format!("suzaku-hydrate-parallel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        {
            let db = PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms)
                     VALUES (1, 'E1', 'shot', 'jpg', 'image', 1024, 800, 600, 1000, 1000)",
                    [],
                )
                .unwrap();
        }
        let lib = Arc::new(LiveLibrary::open(&db_path).unwrap());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let lib_clone = Arc::clone(&lib);
        lib.with_query_conn_locked_for_test(|| {
            std::thread::spawn(move || {
                let hydrated = lib_clone.hydrate_ids(&[1]).unwrap();
                let _ = done_tx.send(hydrated.items.len());
            });
            let count = done_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("hydrate_ids must not block on query_conn");
            assert_eq!(count, 1);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- palette-key backfill: bounded lock holds and an own-commit-aware catalog ----

    pub(crate) fn set_commit_hook(f: impl FnMut() + 'static) {
        BEFORE_OWN_COMMIT_CHECK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }

    pub(crate) fn clear_commit_hook() {
        BEFORE_OWN_COMMIT_CHECK.with(|h| *h.borrow_mut() = None);
    }

    /// Adds `items` image items with `swatches` palette rows each (keys still NULL), straight
    /// into the database, the way an adopted Eagle library or the daemon leaves them.
    fn seed_unfilled_palettes(lib: &LiveLibrary, items: u32, swatches: u32) {
        let db = lib.db.lock().unwrap();
        db.conn()
            .execute_batch(&format!(
                "BEGIN;
                 WITH RECURSIVE n(i) AS (SELECT 10000 UNION ALL SELECT i + 1 FROM n WHERE i < {last})
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                   SELECT i, 'SYN' || i, 'syn' || i, 'jpg', 'image', i, i FROM n;
                 WITH RECURSIVE k(r) AS (SELECT 0 UNION ALL SELECT r + 1 FROM k WHERE r < {top})
                 INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                   SELECT i.id, k.r, (i.id * 37 + k.r * 91) % 256, (i.id * 53 + k.r * 17) % 256,
                          (i.id * 11 + k.r * 113) % 256, 0.2, 0
                   FROM items i, k WHERE i.id >= 10000;
                 COMMIT;",
                last = 10_000 + items - 1,
                top = swatches - 1,
            ))
            .expect("seed synthetic palettes");
    }

    fn unfilled_palette_rows(lib: &LiveLibrary) -> i64 {
        lib.db
            .lock()
            .unwrap()
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM item_palettes WHERE exact_bin IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn a_backfill_transaction_stops_at_its_time_budget() {
        let (lib, dir) = seeded_library("backfill-budget");
        seed_unfilled_palettes(&lib, 400, 5);
        let total = unfilled_palette_rows(&lib);
        assert_eq!(total, 2_000);
        // A spent budget still makes progress (a whole 16-row stride), but never takes the
        // whole batch: the lock is let go while most rows are still waiting.
        let step = lib
            .backfill_palette_step(PALETTE_BACKFILL_ROWS, std::time::Duration::ZERO)
            .unwrap();
        assert!(
            step.filled > 0 && step.filled < 100,
            "filled {}",
            step.filled
        );
        assert_eq!(unfilled_palette_rows(&lib), total - step.filled as i64);
        // The batch size caps a transaction too, and the loop in the background thread
        // reaches the end with every row filled exactly once.
        let step = lib
            .backfill_palette_step(PALETTE_BACKFILL_ROWS, std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(step.filled, PALETTE_BACKFILL_ROWS);
        while lib.backfill_palette_keys(PALETTE_BACKFILL_ROWS).unwrap() > 0 {}
        assert_eq!(unfilled_palette_rows(&lib), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// S3: the palette backfill must not keep the catalog from ever staying warm. It waits
    /// while a build runs (a build stamped before one of its commits arrives stale and is
    /// dropped) and its commits restamp the warm catalog afterwards.
    #[test]
    fn the_backfill_waits_for_the_catalog_build_and_then_keeps_the_catalog_warm() {
        let (lib, dir) = seeded_library("backfill-after-build");
        seed_unfilled_palettes(&lib, 60, 3);
        let total = unfilled_palette_rows(&lib);
        let lib = Arc::new(lib);
        lib.catalog_building.store(true, Ordering::Release);
        let worker = {
            let lib = Arc::clone(&lib);
            std::thread::spawn(move || lib.run_palette_backfill(false, |_| {}))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(
            unfilled_palette_rows(&lib),
            total,
            "no commit while the catalog is building"
        );
        // The build finishes: the catalog goes live, then the backfill runs through.
        tests::install_catalog(&lib);
        let before = lib.catalog_stamp();
        lib.catalog_building.store(false, Ordering::Release);
        worker.join().unwrap();
        assert_eq!(unfilled_palette_rows(&lib), 0);
        assert!(
            lib.with_fresh_catalog(|_| ()).is_some(),
            "the catalog is still warm after the whole backfill"
        );
        assert_ne!(
            lib.catalog_stamp(),
            before,
            "restamped over the backfill's commits"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_backfill_fsync_relief_is_wal_only() {
        assert!(backfill_pragmas(true).contains("synchronous = NORMAL"));
        assert!(!backfill_pragmas(false).contains("synchronous"));
    }

    /// A busy database (the daemon holds the write lock past the timeout) must not end the
    /// backfill: it retries and finishes once the lock is gone.
    #[test]
    fn the_backfill_retries_a_busy_database_instead_of_stopping() {
        let (lib, dir) = seeded_library("backfill-busy");
        seed_unfilled_palettes(&lib, 30, 3);
        // A busy database fails at once instead of waiting.
        lib.exec_sql_for_test("PRAGMA busy_timeout = 0;");
        lib.writer_patience_ms.store(0, Ordering::Relaxed);
        let lib = Arc::new(lib);
        let other = rusqlite::Connection::open(&lib.db_path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let worker = {
            let lib = Arc::clone(&lib);
            std::thread::spawn(move || lib.run_palette_backfill(false, |_| {}))
        };
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert!(
            !worker.is_finished(),
            "a busy database is retried, not the end of the backfill"
        );
        assert!(unfilled_palette_rows(&lib) > 0, "still waiting");
        other.execute_batch("ROLLBACK").unwrap();
        worker.join().unwrap();
        assert_eq!(
            unfilled_palette_rows(&lib),
            0,
            "retried after the lock went away"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Another process holding SQLite's write lock must not park every user of the writer
    /// connection behind the writer's busy timeout: the mutex is released while it waits.
    #[test]
    fn a_write_waiting_for_another_process_does_not_hold_the_writer_mutex() {
        let (lib, dir) = seeded_library("writer-ready");
        let lib = Arc::new(lib);
        let other = rusqlite::Connection::open(&lib.db_path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let writer = {
            let lib = Arc::clone(&lib);
            std::thread::spawn(move || lib.batch_set_rating(&[ItemId(1)], 4))
        };
        std::thread::sleep(std::time::Duration::from_millis(150));
        // Sample the mutex while the write waits: holding it across the busy wait would make
        // most samples wait; releasing it between probes keeps the typical wait tiny (a single
        // sample can still be stretched by scheduler jitter on a loaded machine).
        let mut waits = Vec::new();
        let until = std::time::Instant::now() + std::time::Duration::from_millis(800);
        while std::time::Instant::now() < until {
            let t = std::time::Instant::now();
            drop(lib.db.lock().unwrap());
            waits.push(t.elapsed());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        waits.sort();
        let median = waits[waits.len() / 2];
        let worst = *waits.last().unwrap();
        assert!(
            median < std::time::Duration::from_millis(60),
            "the waiting write typically holds the mutex for {median:?}"
        );
        assert!(
            worst < std::time::Duration::from_millis(2_500),
            "the waiting write held the mutex for {worst:?}"
        );
        other.execute_batch("ROLLBACK").unwrap();
        writer
            .join()
            .unwrap()
            .expect("the write goes through once the lock is free");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_backfill_keeps_the_warm_catalog_and_its_smart_views() {
        let (lib, dir) = seeded_library("backfill-warm");
        seed_unfilled_palettes(&lib, 50, 3);
        tests::install_catalog(&lib);
        let before = lib
            .with_fresh_catalog(|cat| cat.ids.len())
            .expect("warm catalog");
        assert!(lib.backfill_palette_keys(100).unwrap() > 0);
        assert_eq!(
            lib.with_fresh_catalog(|cat| cat.ids.len()),
            Some(before),
            "bookkeeping must not cost a rebuild of the catalog"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A backfill step landing between another write's commit and that write's catalog seal
    /// (the writer mutex is free in between) used to fail both proofs and throw the warm
    /// catalog away: its commits are bookkeeping and must cost no rebuild.
    #[test]
    fn a_backfill_step_between_an_edit_and_its_seal_keeps_the_catalog_warm() {
        let (lib, dir) = seeded_library("backfill-between");
        seed_unfilled_palettes(&lib, 50, 3);
        tests::install_catalog(&lib);
        let lib = Arc::new(lib);
        let unfilled = unfilled_palette_rows(&lib);
        let backfiller = Arc::clone(&lib);
        let mut once = true;
        set_commit_hook(move || {
            if std::mem::take(&mut once) {
                // Another thread, like the real backfill (and the hook is thread-local).
                let lib = Arc::clone(&backfiller);
                std::thread::spawn(move || lib.backfill_palette_keys(100).expect("backfill"))
                    .join()
                    .expect("backfill thread");
            }
        });
        lib.batch_set_rating(&[ItemId(1)], 4).expect("rate");
        clear_commit_hook();
        assert!(
            unfilled_palette_rows(&lib) < unfilled,
            "the backfill step committed"
        );
        let rated = lib
            .with_fresh_catalog(|cat| {
                cat.slot_of(1)
                    .is_some_and(|slot| cat.by_rating[4].contains(slot))
            })
            .expect("still warm: the backfill's commit is bookkeeping");
        assert!(rated, "and the edit is patched in");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The writer waits at most its patience for another process's write lock, then fails
    /// with a clear error instead of a second full busy-timeout wait on the caller's thread.
    #[test]
    fn a_write_blocked_past_its_patience_fails_fast_with_a_busy_error() {
        let (lib, dir) = seeded_library("writer-patience");
        lib.writer_patience_ms.store(200, Ordering::Relaxed);
        let other = rusqlite::Connection::open(&lib.db_path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();
        let err = lib.batch_set_rating(&[ItemId(1)], 4).expect_err("busy");
        let waited = started.elapsed();
        assert!(err.to_string().contains("busy"), "{err}");
        assert!(
            waited < std::time::Duration::from_secs(2),
            "gave up after its patience, not a busy timeout on top: {waited:?}"
        );
        other.execute_batch("ROLLBACK").unwrap();
        lib.batch_set_rating(&[ItemId(1)], 4)
            .expect("goes through once the lock is free");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_foreign_commit_beside_a_backfill_drops_the_catalog() {
        let (lib, dir) = seeded_library("backfill-foreign");
        seed_unfilled_palettes(&lib, 50, 3);
        tests::install_catalog(&lib);
        let path = lib.db_path.clone();
        set_commit_hook(move || {
            let other = rusqlite::Connection::open(&path).expect("second connection");
            other
                .execute("UPDATE items SET rating = 4 WHERE id = 1", [])
                .expect("foreign write");
        });
        assert!(lib.backfill_palette_keys(100).unwrap() > 0);
        clear_commit_hook();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_none(),
            "a catalog that cannot see the daemon's commit must not be re-stamped as current"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// QS1: a foreign commit that lands right after our own commit (the SQLite lock is gone at
    /// COMMIT, before the writer mutex guard is dropped) used to be folded into the catalog's
    /// new version stamp: the patched catalog then claimed to include a write it never saw.
    #[test]
    fn a_foreign_commit_right_after_ours_drops_the_catalog_on_every_patch_path() {
        let (lib, dir) = seeded_library("own-commit-proof");
        tests::install_catalog(&lib);
        let path = lib.db_path.clone();
        set_commit_hook(move || {
            let other = rusqlite::Connection::open(&path).expect("second connection");
            other
                .execute("UPDATE items SET name = 'by-daemon' WHERE id = 7", [])
                .expect("foreign write");
        });
        lib.batch_set_rating(&[ItemId(1)], 3).expect("rate");
        clear_commit_hook();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_none(),
            "a patch must not stamp a commit it did not see"
        );
        // The same for a bookkeeping restamp (item edits).
        tests::install_catalog(&lib);
        let path = lib.db_path.clone();
        set_commit_hook(move || {
            let other = rusqlite::Connection::open(&path).expect("second connection");
            other
                .execute("UPDATE items SET name = 'again' WHERE id = 7", [])
                .expect("foreign write");
        });
        lib.set_item_edit(
            ItemId(3),
            Some(phoenix_core::ItemEdit {
                turns: 1,
                flip_h: true,
                crop: None,
            }),
        )
        .expect("edit");
        clear_commit_hook();
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        // And a plain own write keeps patching in place.
        tests::install_catalog(&lib);
        lib.batch_set_rating(&[ItemId(2)], 5).expect("rate");
        assert!(
            lib.with_fresh_catalog(|_| ()).is_some(),
            "no foreign commit: patched in place"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Measures the writer-lock hold of the palette-key backfill on a large synthetic library:
    /// `cargo test --release -p phoenix-desktop palette_backfill_lock_hold -- --ignored
    /// --nocapture` (`SUZAKU_BENCH_ITEMS` items, default 300 000, five swatches each).
    #[test]
    #[ignore = "benchmark: builds a 1.5M-row synthetic library"]
    fn palette_backfill_lock_hold_on_a_large_library() {
        let items: u32 = std::env::var("SUZAKU_BENCH_ITEMS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300_000);
        let (lib, dir) = seeded_library("backfill-bench");
        seed_unfilled_palettes(&lib, items, 5);
        let total = unfilled_palette_rows(&lib);
        eprintln!("synthetic library: {items} items, {total} palette rows");
        // Baseline: the single UPDATE the first implementation ran per 20 000-row batch,
        // timed from lock acquisition to commit.
        let old_sql = format!(
            "UPDATE item_palettes AS cp SET \
               exact_bin = CASE WHEN {PLACEHOLDER_SWATCH_SQL} THEN cp.oklab_bin \
                                ELSE srgb_bin(cp.r, cp.g, cp.b) END, \
               hue_bucket = CASE WHEN {PLACEHOLDER_SWATCH_SQL} THEN bin_bucket(cp.oklab_bin) \
                                 ELSE rgb_bucket(cp.r, cp.g, cp.b) END \
             WHERE (cp.item_id, cp.rank) IN \
               (SELECT item_id, rank FROM item_palettes WHERE exact_bin IS NULL LIMIT ?1)"
        );
        let mut old_holds = Vec::new();
        for _ in 0..3 {
            let mut db = lib.db.lock().unwrap();
            let started = std::time::Instant::now();
            let (tx, _) = lib.begin_write(db.conn_mut()).unwrap();
            tx.execute(&old_sql, [20_000i64]).unwrap();
            tx.commit().unwrap();
            old_holds.push(started.elapsed());
        }
        eprintln!("BEFORE (20 000-row UPDATE per lock hold): {old_holds:?}");
        let mut holds = Vec::new();
        let mut commits = Vec::new();
        let started = std::time::Instant::now();
        lib.run_palette_backfill(false, |step| {
            holds.push(step.held);
            commits.push(step.commit);
            if holds.len() % 500 == 0 {
                let tail = &holds[holds.len() - 500..];
                eprintln!(
                    "  {} batches, {:?} elapsed, last 500: avg hold {:?}, max {:?}",
                    holds.len(),
                    started.elapsed(),
                    tail.iter().sum::<std::time::Duration>() / 500,
                    tail.iter().max().unwrap()
                );
                eprintln!(
                    "    max commit in that window {:?}",
                    commits[commits.len() - 500..].iter().max().unwrap()
                );
            }
        });
        holds.sort_unstable();
        eprintln!(
            "AFTER: {} batches in {:?}, median {:?}, p90 {:?}, p99 {:?}, max {:?}",
            holds.len(),
            started.elapsed(),
            holds[holds.len() / 2],
            holds[holds.len() * 9 / 10],
            holds[holds.len() * 99 / 100],
            holds.last().unwrap()
        );
        assert_eq!(unfilled_palette_rows(&lib), 0);
        // Wall-clock maxima on a shared, loaded machine include whatever else hits the disk;
        // the typical hold is what the batch size and budget control.
        assert!(
            holds[holds.len() * 9 / 10] < std::time::Duration::from_millis(100),
            "p90 hold {:?}",
            holds[holds.len() * 9 / 10]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn count_all_uses_partial_covering_indexes_and_matches_exact_counts() {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-count-all-plan-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("phoenix.db");
        {
            let db = PhoenixDb::open(&db_path).unwrap();
            let c = db.conn();
            c.execute_batch(
                "INSERT INTO folders (id, parent_id, name) VALUES
                    (1, NULL, 'Alpha'),
                    (2, NULL, 'Beta'),
                    (3, 1, 'Child');
                 -- 1: active, unsorted, untagged
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, favourite, trashed_at_ms, tags_text)
                 VALUES
                    (1, 'E1', 'a', 'jpg', 'image', 1, 1, 0, NULL, ''),
                    -- 2: active, unsorted, tagged, favourite
                    (2, 'E2', 'b', 'jpg', 'image', 2, 2, 1, NULL, 'portrait'),
                    -- 3: active, single folder (1), untagged
                    (3, 'E3', 'c', 'jpg', 'image', 3, 3, 0, NULL, ''),
                    -- 4: active, multi-folder (1, 2, 3), tagged, favourite
                    (4, 'E4', 'd', 'jpg', 'image', 4, 4, 1, NULL, 'sky'),
                    -- 5: active, multi-folder (2, 3), untagged, favourite
                    (5, 'E5', 'e', 'jpg', 'image', 5, 5, 1, NULL, ''),
                    -- 6: trashed, unsorted, favourite, untagged (excluded from active/fav/untagged/unsorted)
                    (6, 'E6', 'f', 'jpg', 'image', 6, 6, 1, 9000, ''),
                    -- 7: trashed, single folder (1), tagged
                    (7, 'E7', 'g', 'jpg', 'image', 7, 7, 0, 9001, 'old'),
                    -- 8: trashed, multi-folder (1, 2), untagged, favourite
                    (8, 'E8', 'h', 'jpg', 'image', 8, 8, 1, 9002, '');
                 INSERT INTO item_folders (item_id, folder_id, position) VALUES
                    (3, 1, 0),
                    (4, 1, 1), (4, 2, 0), (4, 3, 0),
                    (5, 2, 1), (5, 3, 1),
                    (7, 1, 2),
                    (8, 1, 3), (8, 2, 2);",
            )
            .unwrap();
        }

        let lib = LiveLibrary::open(&db_path).unwrap();
        {
            let db = lib.aux();
            let conn = db.conn();

            // Verify EXPLAIN QUERY PLAN for `count_all` and both `bootstrap()` folder-count
            // queries — both with default `sqlite_stat1` and after wiping `sqlite_stat1`.
            let assert_plans = |conn: &rusqlite::Connection, phase: &str| {
                let explain = |sql: &str| -> Vec<String> {
                    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                    stmt.query_map([], |r| r.get::<_, String>(3))
                        .unwrap()
                        .map(Result::unwrap)
                        .collect()
                };

                let plan = explain(manage::COUNT_ALL_SQL);
                let joined = plan.join("\n");
                assert!(
                    joined.contains("USING COVERING INDEX idx_items_active_"),
                    "[{phase}] active count must use partial covering index:\n{joined}"
                );
                assert!(
                    joined.contains("USING COVERING INDEX idx_items_active_fav"),
                    "[{phase}] favourites count must use idx_items_active_fav:\n{joined}"
                );
                assert!(
                    joined.contains("USING COVERING INDEX idx_items_trashed"),
                    "[{phase}] trash count must use idx_items_trashed:\n{joined}"
                );
                assert!(
                    joined.contains("USING COVERING INDEX idx_items_active_untagged"),
                    "[{phase}] untagged count must use idx_items_active_untagged:\n{joined}"
                );
                assert!(
                    !plan
                        .iter()
                        .any(|line| line.contains("SCAN items") && !line.contains("COVERING INDEX")),
                    "[{phase}] count_all must never full-scan items table:\n{joined}"
                );
                assert!(
                    !joined.contains("INTEGER PRIMARY KEY"),
                    "[{phase}] count_all must not do items table row lookups:\n{joined}"
                );

                let folder_plan = explain(BOOTSTRAP_FOLDER_COUNTS_SQL);
                let folder_joined = folder_plan.join("\n");
                assert!(
                    folder_joined.contains("USING COVERING INDEX idx_item_folders_folder"),
                    "[{phase}] bootstrap folder counts must use covering index:\n{folder_joined}"
                );
                assert!(
                    !folder_plan
                        .iter()
                        .any(|line| line.contains("SCAN items") && !line.contains("COVERING INDEX")),
                    "[{phase}] bootstrap folder counts must not scan items:\n{folder_joined}"
                );
                assert!(
                    !folder_joined.contains("INTEGER PRIMARY KEY"),
                    "[{phase}] bootstrap folder counts must not do row lookups:\n{folder_joined}"
                );

                let trashed_plan = explain(BOOTSTRAP_TRASHED_FOLDER_COUNTS_SQL);
                let trashed_joined = trashed_plan.join("\n");
                assert!(
                    trashed_joined.contains("USING COVERING INDEX idx_items_trashed"),
                    "[{phase}] bootstrap trashed folder counts must use idx_items_trashed:\n{trashed_joined}"
                );
                assert!(
                    !trashed_plan
                        .iter()
                        .any(|line| line.contains("SCAN items") && !line.contains("COVERING INDEX")),
                    "[{phase}] bootstrap trashed folder counts must not full-scan items:\n{trashed_joined}"
                );
                assert!(
                    !trashed_joined.contains("INTEGER PRIMARY KEY"),
                    "[{phase}] bootstrap trashed folder counts must not do items row lookups:\n{trashed_joined}"
                );
            };

            assert_plans(conn, "with sqlite_stat1");

            // Verify exact count parity against reference scan, explicit expectations, and FastCatalog.
            let counts = manage::count_all(conn);
            let reference = conn
                .query_row(
                    "SELECT
                        COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NULL THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NULL AND i.favourite != 0 THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NOT NULL THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NULL
                            AND NOT EXISTS (SELECT 1 FROM item_folders f WHERE f.item_id = i.id)
                            THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NULL AND i.tags_text = '' THEN 1 ELSE 0 END), 0)
                     FROM items i",
                    [],
                    |r| {
                        Ok(LibraryCounts {
                            total_items: r.get(0)?,
                            favourites: r.get(1)?,
                            trash: r.get(2)?,
                            unsorted: r.get(3)?,
                            untagged: r.get(4)?,
                        })
                    },
                )
                .unwrap();
            assert_eq!(counts, reference);
            assert_eq!(
                counts,
                LibraryCounts {
                    total_items: 5,
                    favourites: 3,
                    trash: 3,
                    unsorted: 2,
                    untagged: 3,
                }
            );

            let catalog_counts = FastCatalog::build_from_conn(conn).unwrap().counts();
            assert_eq!(counts, catalog_counts);

            // Drop all `sqlite_stat1` entries and reload planner state: `CROSS JOIN` must keep
            // the trashed-folder query anchored on `idx_items_trashed` without row lookups.
            drop(db);
            lib.exec_sql_for_test("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;");
            let no_stats_lib = LiveLibrary::open(&db_path).unwrap();
            let no_stats_db = no_stats_lib.aux();
            assert_plans(no_stats_db.conn(), "without sqlite_stat1");
        }

        // Verify bootstrap() computes exact per-folder active direct counts and totals.
        let boot = lib.bootstrap().unwrap();
        assert_eq!(boot.total_items, 5);
        assert_eq!(boot.favourites_count, 3);
        assert_eq!(boot.trash_count, 3);
        assert_eq!(boot.unsorted_count, 2);
        assert_eq!(boot.untagged_count, 3);
        // Folder 1: items 3, 4 active (7, 8 trashed) => direct 2
        // Folder 2: items 4, 5 active (8 trashed) => direct 2
        // Folder 3 (child of 1): items 4, 5 active => direct 2
        assert_eq!(boot.folder_meta[&FolderId(1)].direct_item_count, 2);
        assert_eq!(boot.folder_meta[&FolderId(2)].direct_item_count, 2);
        assert_eq!(boot.folder_meta[&FolderId(3)].direct_item_count, 2);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn push_dsl_sql_tag_queries_use_nocase_and_item_tags_indexes_with_and_without_stats() {
        let (lib, dir) = seed_dsl_library("push_dsl_tag_plans");

        // Also seed a suggested-only assignment so we verify suggested tags are ignored by both
        // positive `tag:` and negative `-tag:` in SQL and FastCatalog.
        let blur_id: u32 = lib
            .aux()
            .conn()
            .query_row("SELECT id FROM tags WHERE name = 'blur'", [], |r| r.get(0))
            .expect("blur tag id");
        lib.insert_suggested_tag_for_test(ItemId(1), TagId(blur_id));

        // Behavioral checks on SQL warm-up path (before FastCatalog is installed).
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        assert_eq!(dsl_ids(&lib, "tag:VERMILION"), vec![1, 2, 3, 8]);
        assert_eq!(dsl_ids(&lib, "tag:blur"), vec![2]);
        assert_eq!(dsl_ids(&lib, "-tag:BLUR"), vec![1, 3, 4, 5, 6, 7, 8]);
        assert_eq!(dsl_ids(&lib, "tag:vermilion -tag:blur"), vec![1, 3, 8]);
        assert_eq!(dsl_ids(&lib, "tag:missing"), Vec::<u32>::new());
        assert_eq!(dsl_ids(&lib, "-tag:missing"), vec![1, 2, 3, 4, 5, 6, 7, 8]);

        let explain_dsl = |conn: &rusqlite::Connection, search: &str| -> Vec<String> {
            let mut q = base_query(None, true);
            q.search = search.to_string();
            let built = LiveLibrary::build_query(&q);
            let sql = format!(
                "EXPLAIN QUERY PLAN {}SELECT i.id FROM items i {} {} {} LIMIT 50",
                built.cte_sql, built.join_sql, built.where_sql, built.order_sql
            );
            let mut stmt = conn.prepare(&sql).expect("prepare plan");
            stmt.query_map(rusqlite::params_from_iter(built.binds.iter()), |r| {
                r.get::<_, String>(3)
            })
            .expect("run explain")
            .map(Result::unwrap)
            .collect()
        };

        let assert_tag_plans = |conn: &rusqlite::Connection, phase: &str| {
            // 1. Exact `exact_tag:` must seek `idx_tags_name_nocase` -> `idx_item_tags_tag`,
            //    and never scan `tags` or `idx_item_tags_tag`.
            let exact_pos = explain_dsl(conn, "exact_tag:vermilion");
            let exact_pos_joined = exact_pos.join("\n");
            let idx_t = exact_pos
                .iter()
                .position(|l| {
                    l.contains("SEARCH t USING COVERING INDEX idx_tags_name_nocase (name=?)")
                })
                .unwrap_or_else(|| {
                    panic!(
                        "[{phase}] positive exact_tag: must seek idx_tags_name_nocase:\n{exact_pos_joined}"
                    )
                });
            let idx_it = exact_pos
                .iter()
                .position(|l| {
                    l.contains("SEARCH it USING COVERING INDEX idx_item_tags_tag")
                        && l.contains("tag_id=?")
                        && l.contains("suggested=?")
                })
                .unwrap_or_else(|| {
                    panic!(
                        "[{phase}] positive exact_tag: must seek idx_item_tags_tag:\n{exact_pos_joined}"
                    )
                });
            assert!(
                idx_t < idx_it,
                "[{phase}] positive exact_tag: must seek tags before item_tags:\n{exact_pos_joined}"
            );
            assert!(
                !exact_pos
                    .iter()
                    .any(|l| l.contains("SCAN t") || l.contains("SCAN it")),
                "[{phase}] positive exact_tag: must never scan tags or item_tags:\n{exact_pos_joined}"
            );

            // 2. Exact `-exact_tag:` must use correlated NOT EXISTS anchored on
            //    `idx_tags_name_nocase` + exact point seek on `item_tags` (never LIST SUBQUERY,
            //    never scanning `tags` or `item_tags`).
            let exact_neg = explain_dsl(conn, "-exact_tag:blur");
            let exact_neg_joined = exact_neg.join("\n");
            assert!(
                exact_neg_joined.contains("CORRELATED SCALAR SUBQUERY")
                    && !exact_neg_joined.contains("LIST SUBQUERY"),
                "[{phase}] negative -exact_tag: must use correlated NOT EXISTS, not NOT IN:\n{exact_neg_joined}"
            );
            let neg_t = exact_neg
                .iter()
                .position(|l| {
                    l.contains("SEARCH t USING COVERING INDEX idx_tags_name_nocase (name=?)")
                })
                .unwrap_or_else(|| {
                    panic!(
                        "[{phase}] negative -exact_tag: must seek idx_tags_name_nocase:\n{exact_neg_joined}"
                    )
                });
            let neg_it = exact_neg
                .iter()
                .position(|l| {
                    (l.contains("SEARCH it USING COVERING INDEX idx_item_tags_tag")
                        && l.contains("tag_id=?")
                        && l.contains("suggested=?")
                        && l.contains("item_id=?"))
                        || (l.contains("SEARCH it USING PRIMARY KEY")
                            && l.contains("item_id=?")
                            && l.contains("tag_id=?"))
                })
                .unwrap_or_else(|| {
                    panic!(
                        "[{phase}] negative -exact_tag: must point-seek item_tags by (item_id, tag_id):\n{exact_neg_joined}"
                    )
                });
            assert!(
                neg_t < neg_it,
                "[{phase}] negative -exact_tag: must seek tags before item_tags:\n{exact_neg_joined}"
            );
            assert!(
                !exact_neg
                    .iter()
                    .any(|l| l.contains("SCAN t") || l.contains("SCAN it")),
                "[{phase}] negative -exact_tag: must never scan tags or item_tags:\n{exact_neg_joined}"
            );

            // 3. Recursive `tag:` must seek `idx_tags_name_nocase` (anchor), `idx_tags_parent`
            //    (recursive step), and `idx_item_tags_tag` (never scanning `tags` or `item_tags`).
            let pos = explain_dsl(conn, "tag:vermilion");
            let pos_joined = pos.join("\n");
            assert!(
                pos_joined.contains("USING COVERING INDEX idx_tags_name_nocase (name=?)"),
                "[{phase}] recursive tag: anchor must seek idx_tags_name_nocase:\n{pos_joined}"
            );
            assert!(
                pos_joined.contains("USING COVERING INDEX idx_tags_parent (parent_id=?)"),
                "[{phase}] recursive tag: step must seek idx_tags_parent:\n{pos_joined}"
            );
            assert!(
                pos.iter().any(|l| {
                    l.contains("SEARCH it USING COVERING INDEX idx_item_tags_tag")
                        && l.contains("tag_id=?")
                        && l.contains("suggested=?")
                }),
                "[{phase}] recursive tag: must seek idx_item_tags_tag:\n{pos_joined}"
            );
            assert!(
                !pos.iter()
                    .any(|l| l.contains("SCAN t") || l.contains("SCAN it")),
                "[{phase}] recursive tag: must never scan tags or item_tags:\n{pos_joined}"
            );

            // 4. Recursive `-tag:` must materialize the non-correlated `NOT IN` list subquery
            //    once using `idx_tags_name_nocase` + `idx_tags_parent` + `idx_item_tags_tag`,
            //    never re-running a correlated recursive CTE per item row.
            let neg = explain_dsl(conn, "-tag:blur");
            let neg_joined = neg.join("\n");
            assert!(
                neg_joined.contains("LIST SUBQUERY") && !neg_joined.contains("CORRELATED"),
                "[{phase}] recursive -tag: must use non-correlated LIST SUBQUERY (NOT IN):\n{neg_joined}"
            );
            assert!(
                neg_joined.contains("USING COVERING INDEX idx_tags_name_nocase (name=?)"),
                "[{phase}] recursive -tag: anchor must seek idx_tags_name_nocase:\n{neg_joined}"
            );
            assert!(
                neg_joined.contains("USING COVERING INDEX idx_tags_parent (parent_id=?)"),
                "[{phase}] recursive -tag: step must seek idx_tags_parent:\n{neg_joined}"
            );
            assert!(
                neg.iter().any(|l| {
                    l.contains("SEARCH it USING COVERING INDEX idx_item_tags_tag")
                        && l.contains("tag_id=?")
                        && l.contains("suggested=?")
                }),
                "[{phase}] recursive -tag: must seek idx_item_tags_tag:\n{neg_joined}"
            );
            assert!(
                !neg.iter()
                    .any(|l| l.contains("SCAN t") || l.contains("SCAN it")),
                "[{phase}] recursive -tag: must never scan tags or item_tags:\n{neg_joined}"
            );

            // 5. Combined `tag:vermilion -tag:blur` preserves both index-backed seeks.
            let both = explain_dsl(conn, "tag:vermilion -tag:blur");
            let both_joined = both.join("\n");
            assert_eq!(
                both.iter()
                    .filter(|l| {
                        l.contains("USING COVERING INDEX idx_tags_name_nocase (name=?)")
                    })
                    .count(),
                2,
                "[{phase}] combined tag: + -tag: must seek idx_tags_name_nocase twice:\n{both_joined}"
            );
            assert!(
                !both
                    .iter()
                    .any(|l| l.contains("SCAN t") || l.contains("SCAN it")),
                "[{phase}] combined tag: + -tag: must never scan tags or item_tags:\n{both_joined}"
            );
        };

        // Phase A: without sqlite_stat1.
        lib.exec_sql_for_test("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;");
        {
            let db = lib.aux();
            assert_tag_plans(db.conn(), "without sqlite_stat1");
        }

        // Phase B: with ANALYZE on the seeded library.
        lib.exec_sql_for_test("ANALYZE;");
        {
            let db = lib.aux();
            assert_tag_plans(db.conn(), "with seeded ANALYZE");
        }

        // Phase C: with synthetic 1.5M-item / 50k-tag / 10M-assignment sqlite_stat1.
        lib.exec_sql_for_test(
            "DELETE FROM sqlite_stat1;
             INSERT INTO sqlite_stat1(tbl, idx, stat) VALUES
               ('items', 'idx_items_active_created_cov', '1500000 1500000 1 1 1 1'),
               ('tags', 'idx_tags_name_nocase', '50000 1'),
               ('tags', 'sqlite_autoindex_tags_1', '50000 1'),
               ('item_tags', 'item_tags', '10000000 7 1'),
               ('item_tags', 'idx_item_tags_tag', '10000000 200 180 1');
             ANALYZE sqlite_schema;",
        );
        {
            let db = lib.aux();
            assert_tag_plans(db.conn(), "with 1.5M-row sqlite_stat1");
        }

        // Behavioral parity with FastCatalog.
        install_catalog(&lib);
        assert_eq!(dsl_ids(&lib, "tag:VERMILION"), vec![1, 2, 3, 8]);
        assert_eq!(dsl_ids(&lib, "tag:blur"), vec![2]);
        assert_eq!(dsl_ids(&lib, "-tag:BLUR"), vec![1, 3, 4, 5, 6, 7, 8]);
        assert_eq!(dsl_ids(&lib, "tag:vermilion -tag:blur"), vec![1, 3, 8]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn surgical_resolved_thumbs_invalidation_and_coalesced_pragma_probes() {
        let dir =
            std::env::temp_dir().join(format!("suzaku-surgical-thumbs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("phoenix.db");

        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            let c = db.conn();
            for id in 1..=3u32 {
                c.execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms) \
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 100, 16, 16, 1000, 1000)",
                    params![id, format!("SURG00000{id}"), format!("item{id}")],
                )
                .unwrap();
                let info_dir = dir.join("uploads").join(format!("SURG00000{id}.info"));
                std::fs::create_dir_all(&info_dir).unwrap();
                let thumb = info_dir.join(format!("item{id}_thumbnail.jpg"));
                std::fs::write(&thumb, b"fake-thumb-v1").unwrap();
            }
        }

        let lib = LiveLibrary::open(&db_path).unwrap();
        let _ = lib.hydrate_ids(&[1, 2, 3]).unwrap();
        {
            let thumbs = lib.resolved_thumbs.lock().unwrap();
            assert_eq!(thumbs.len(), 3, "all 3 items populated in resolved_thumbs");
        }

        // (a) Unrelated external SQLite commit (folder/tag table write without bumping any
        // item's `modified_at_ms`) must NOT evict ANY `resolved_thumbs` entry.
        {
            let foreign = rusqlite::Connection::open(&db_path).unwrap();
            foreign
                .execute(
                    "INSERT INTO folders (id, name, modified_at_ms) VALUES (10, 'External Folder', 2000)",
                    [],
                )
                .unwrap();
        }
        lib.sync_foreign_thumbnail_state_now();
        {
            let thumbs = lib.resolved_thumbs.lock().unwrap();
            assert_eq!(
                thumbs.len(),
                3,
                "unrelated external commit must preserve all resolved_thumbs entries"
            );
            assert!(thumbs.contains_key(&ItemId(1)));
            assert!(thumbs.contains_key(&ItemId(2)));
            assert!(thumbs.contains_key(&ItemId(3)));
        }

        // (b) External `modified_at_ms` update on ItemId(2) must surgically evict ONLY ItemId(2),
        // leaving ItemId(1) and ItemId(3) cached in `resolved_thumbs`.
        let item2_old_path = lib
            .resolved_thumbs
            .lock()
            .unwrap()
            .get(&ItemId(2))
            .cloned()
            .expect("item 2 cached");
        {
            let foreign = rusqlite::Connection::open(&db_path).unwrap();
            foreign
                .execute("UPDATE items SET modified_at_ms = 5000 WHERE id = 2", [])
                .unwrap();
        }
        lib.sync_foreign_thumbnail_state_now();
        {
            let thumbs = lib.resolved_thumbs.lock().unwrap();
            assert!(
                !thumbs.contains_key(&ItemId(2)),
                "externally updated item 2 must be surgically evicted"
            );
            assert!(
                thumbs.contains_key(&ItemId(1)),
                "unaffected item 1 must remain cached"
            );
            assert!(
                thumbs.contains_key(&ItemId(3)),
                "unaffected item 3 must remain cached"
            );
        }
        // Re-resolving item 2 re-populates `resolved_thumbs` cleanly.
        assert_eq!(
            lib.resolve_thumb_for_item(ItemId(2)).as_deref(),
            Some(item2_old_path.as_path())
        );

        // (c) Hot-path cache hits on `resolve_thumb_for_item` must coalesce PRAGMA data_version
        // probes instead of acquiring `dv_conn` on every lookup.
        let probes_before = lib.thumb_dv_probe_count.load(Ordering::Relaxed);
        for _ in 0..200 {
            assert!(lib.resolve_thumb_for_item(ItemId(1)).is_some());
            assert!(lib.resolve_thumb_for_item(ItemId(2)).is_some());
            assert!(lib.resolve_thumb_for_item(ItemId(3)).is_some());
        }
        let probes_after = lib.thumb_dv_probe_count.load(Ordering::Relaxed);
        assert!(
            probes_after.saturating_sub(probes_before) <= 1,
            "600 hot-path resolve_thumb_for_item hits executed {} PRAGMA probes (expected <= 1)",
            probes_after.saturating_sub(probes_before)
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bulk_external_item_updates_trigger_bounded_fallback_clear() {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-bulk-fallback-thumbs-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("phoenix.db");
        let total = (SURGICAL_THUMB_INVALIDATION_LIMIT + 10) as u32;

        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            let c = db.conn();
            let mut stmt = c
                .prepare(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms) \
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 100, 16, 16, 1000, 1000)",
                )
                .unwrap();
            for id in 1..=total {
                stmt.execute(params![id, format!("BULK{id:06}"), format!("b{id}")])
                    .unwrap();
            }
        }

        let lib = LiveLibrary::open(&db_path).unwrap();
        {
            let mut thumbs = lib.resolved_thumbs.lock().unwrap();
            thumbs.insert(ItemId(1), dir.join("a.jpg"));
            thumbs.insert(ItemId(2), dir.join("b.jpg"));
        }

        // Bulk external update exceeding SURGICAL_THUMB_INVALIDATION_LIMIT triggers safe clear.
        {
            let foreign = rusqlite::Connection::open(&db_path).unwrap();
            foreign
                .execute("UPDATE items SET modified_at_ms = 9000", [])
                .unwrap();
        }
        lib.sync_foreign_thumbnail_state_now();
        assert!(
            lib.resolved_thumbs.lock().unwrap().is_empty(),
            "bulk external update over threshold must fall back to clearing resolved_thumbs"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn local_bulk_rating_and_tag_writes_preserve_resolved_thumbs() {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-local-bulk-preserve-thumbs-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("phoenix.db");
        let total = (SURGICAL_THUMB_INVALIDATION_LIMIT + 50) as u32;

        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            let c = db.conn();
            let mut stmt = c
                .prepare(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms) \
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 100, 16, 16, 1000, 1000)",
                )
                .unwrap();
            for id in 1..=total {
                stmt.execute(params![id, format!("LOCL{id:06}"), format!("loc{id}")])
                    .unwrap();
            }
        }

        let lib = LiveLibrary::open(&db_path).unwrap();
        {
            let mut thumbs = lib.resolved_thumbs.lock().unwrap();
            for id in 1..=32u32 {
                thumbs.insert(ItemId(id), dir.join(format!("thumb_{id}.jpg")));
            }
        }

        // Local bulk rating edit across > SURGICAL_THUMB_INVALIDATION_LIMIT items must NOT
        // wipe `resolved_thumbs`.
        let all_ids: Vec<ItemId> = (1..=total).map(ItemId).collect();
        lib.batch_set_rating(&all_ids, 5).unwrap();
        lib.sync_foreign_thumbnail_state_now();
        assert_eq!(
            lib.resolved_thumbs.lock().unwrap().len(),
            32,
            "local bulk >1024 rating write must preserve all resolved_thumbs entries"
        );

        // Unsealed local write (`add_tag`) must also preserve `resolved_thumbs`.
        lib.add_tag(ItemId(1), "favorite-style", 2000).unwrap();
        lib.sync_foreign_thumbnail_state_now();
        assert_eq!(
            lib.resolved_thumbs.lock().unwrap().len(),
            32,
            "local add_tag write must preserve all resolved_thumbs entries"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn equal_ms_below_watermark_and_external_delete_are_surgically_evicted() {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-watermark-edge-cases-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("phoenix.db");

        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            let c = db.conn();
            let specs = [
                (1u32, 5000i64),
                (2u32, 1000i64),
                (3u32, 1000i64),
                (4u32, 1000i64),
            ];
            for (id, mod_ms) in specs {
                c.execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms) \
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 100, 16, 16, 1000, ?4)",
                    params![id, format!("EDGE00000{id}"), format!("edge{id}"), mod_ms],
                )
                .unwrap();
                let info_dir = dir.join("uploads").join(format!("EDGE00000{id}.info"));
                std::fs::create_dir_all(&info_dir).unwrap();
                std::fs::write(info_dir.join(format!("edge{id}_thumbnail.jpg")), b"thumb").unwrap();
            }
        }

        let lib = LiveLibrary::open(&db_path).unwrap();
        let _ = lib.hydrate_ids(&[1, 2, 3, 4]).unwrap();
        assert_eq!(lib.resolved_thumbs.lock().unwrap().len(), 4);

        // 1. Equal-ms tie: foreign update sets ItemId(2) to the exact current watermark (5000).
        {
            let foreign = rusqlite::Connection::open(&db_path).unwrap();
            foreign
                .execute("UPDATE items SET modified_at_ms = 5000 WHERE id = 2", [])
                .unwrap();
        }
        lib.sync_foreign_thumbnail_state_now();
        {
            let thumbs = lib.resolved_thumbs.lock().unwrap();
            assert!(
                !thumbs.contains_key(&ItemId(2)),
                "equal-ms tie item 2 evicted"
            );
            assert!(thumbs.contains_key(&ItemId(1)), "item 1 preserved");
            assert!(thumbs.contains_key(&ItemId(3)), "item 3 preserved");
            assert!(thumbs.contains_key(&ItemId(4)), "item 4 preserved");
        }

        // 2. Below-watermark external update: ItemId(3) changes 1000 -> 2000 (< watermark 5000).
        {
            let foreign = rusqlite::Connection::open(&db_path).unwrap();
            foreign
                .execute("UPDATE items SET modified_at_ms = 2000 WHERE id = 3", [])
                .unwrap();
        }
        lib.sync_foreign_thumbnail_state_now();
        {
            let thumbs = lib.resolved_thumbs.lock().unwrap();
            assert!(
                !thumbs.contains_key(&ItemId(3)),
                "<= watermark update on item 3 must be evicted"
            );
            assert!(thumbs.contains_key(&ItemId(1)), "item 1 preserved");
            assert!(thumbs.contains_key(&ItemId(4)), "item 4 preserved");
        }

        // 3. External DELETE FROM items: ItemId(4) deleted externally.
        {
            let foreign = rusqlite::Connection::open(&db_path).unwrap();
            foreign
                .execute("DELETE FROM items WHERE id = 4", [])
                .unwrap();
        }
        lib.sync_foreign_thumbnail_state_now();
        {
            let thumbs = lib.resolved_thumbs.lock().unwrap();
            assert!(
                !thumbs.contains_key(&ItemId(4)),
                "externally deleted item 4 must be evicted"
            );
            assert!(
                thumbs.contains_key(&ItemId(1)),
                "surviving item 1 preserved"
            );
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dv_conn_and_ui_catalog_check_never_block_behind_thumb_sync_conn() {
        let (lib, dir) = seeded_library("dv-conn-never-blocks-on-thumb-sync");
        install_catalog(&lib);
        let lib = Arc::new(lib);
        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = Arc::clone(&woke);
        LiveLibrary::enable_catalog_recheck(
            &lib,
            Some(Arc::new(move || {
                woke_flag.store(true, Ordering::Release);
            })),
        );
        {
            let mut thumbs = lib.resolved_thumbs.lock().unwrap();
            thumbs.insert(ItemId(1), dir.join("thumb1.jpg"));
        }

        // Simulate a heavy query holding `thumb_sync_conn` while a foreign commit arrives.
        let thumb_guard = lib.thumb_sync_conn.lock().unwrap();
        {
            let foreign = rusqlite::Connection::open(&lib.db_path).unwrap();
            foreign
                .execute("UPDATE items SET modified_at_ms = 99999 WHERE id = 1", [])
                .unwrap();
        }

        // UI-thread calls (`current_data_version`, `cached_folder_covers`, `with_fresh_catalog`)
        // MUST return immediately without waiting on `thumb_sync_conn`!
        let started = std::time::Instant::now();
        let _dv = lib.current_data_version();
        let _covers = lib.cached_folder_covers(&[FolderId(1)]);
        let _res = lib.with_fresh_catalog(|c| c.ids.len());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "UI freshness check must not block on thumb_sync_conn (took {:?})",
            started.elapsed()
        );

        // Once `thumb_sync_conn` is released, the background foreign-sync thread finishes and
        // surgically evicts ItemId(1).
        drop(thumb_guard);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if !lib.resolved_thumbs.lock().unwrap().contains_key(&ItemId(1)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !lib.resolved_thumbs.lock().unwrap().contains_key(&ItemId(1)),
            "background foreign-commit sync must evict externally updated ItemId(1)"
        );
        assert!(
            woke.load(Ordering::Acquire),
            "background foreign-commit sync must wake the UI after evicting stale entries"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fast_watermark_queries_use_index_seeks_not_full_table_scans() {
        let (lib, dir) = seeded_library("watermark-query-plan");
        let conn = lib.thumb_sync_conn.lock().unwrap();
        let mod_plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT MAX(modified_at_ms) FROM items",
                [],
                |r| r.get::<_, String>(3),
            )
            .unwrap();
        assert!(
            mod_plan.contains("idx_items_modified_at") && mod_plan.contains("SEARCH"),
            "MAX(modified_at_ms) must use idx_items_modified_at seek, got: {mod_plan}"
        );
        let id_plan: String = conn
            .query_row("EXPLAIN QUERY PLAN SELECT MAX(id) FROM items", [], |r| {
                r.get::<_, String>(3)
            })
            .unwrap();
        assert!(
            id_plan.contains("SEARCH"),
            "MAX(id) must use PK B-tree seek, got: {id_plan}"
        );
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn local_cardinality_hook_tracks_inserts_and_deletes_without_breaking_foreign_delete_detection()
    {
        let (lib, dir) = seeded_library("local-cardinality-hook");
        let before = lib.local_cardinality_commits.load(Ordering::Acquire);
        // Scalar UPDATE must NOT bump `local_cardinality_commits`.
        lib.batch_set_rating(&[ItemId(1)], 5).unwrap();
        assert_eq!(
            lib.local_cardinality_commits.load(Ordering::Acquire),
            before,
            "scalar UPDATE must not bump local_cardinality_commits"
        );
        // Local DELETE on `items` MUST bump `local_cardinality_commits`.
        lib.exec_sql_for_test("DELETE FROM items WHERE id = 7;");
        assert!(
            lib.local_cardinality_commits.load(Ordering::Acquire) > before,
            "DELETE FROM items must bump local_cardinality_commits"
        );
        lib.sync_foreign_thumbnail_state_now();
        // Fill resolved_thumbs past SURGICAL_THUMB_INVALIDATION_LIMIT so delete detection relies
        // on `item_count` tracking.
        {
            let mut thumbs = lib.resolved_thumbs.lock().unwrap();
            for id in 1..=(SURGICAL_THUMB_INVALIDATION_LIMIT as u32 + 16) {
                thumbs.insert(ItemId(id), dir.join(format!("t_{id}.jpg")));
            }
        }
        {
            let foreign = rusqlite::Connection::open(&lib.db_path).unwrap();
            foreign
                .execute("DELETE FROM items WHERE id = 6", [])
                .unwrap();
        }
        lib.sync_foreign_thumbnail_state_now();
        assert!(
            lib.resolved_thumbs.lock().unwrap().is_empty(),
            "external delete above surgical limit must still clear resolved_thumbs"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn with_backfill_pragmas_restores_pragmas_on_panic() {
        let (lib, dir) = seeded_library("backfill-pragmas-panic-restore");
        let (prior_auto, prior_sync): (i64, i64) = {
            let db = lib.db.lock().unwrap();
            let auto = db
                .conn()
                .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
                .unwrap();
            let sync = db
                .conn()
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap();
            (auto, sync)
        };
        assert_ne!(prior_auto, 0, "default wal_autocheckpoint should be > 0");

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut db = lib.db.lock().unwrap();
            LiveLibrary::with_backfill_pragmas(&mut db, |db| {
                let during_auto: i64 = db
                    .conn()
                    .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(during_auto, 0, "backfill pragmas should be active inside f");
                panic!("simulated backfill panic");
            });
        }));
        assert!(panicked.is_err(), "closure must have panicked");

        let db = lib.db.lock().unwrap_or_else(|e| e.into_inner());
        let after_auto: i64 = db
            .conn()
            .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
            .unwrap();
        let after_sync: i64 = db
            .conn()
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            after_auto, prior_auto,
            "wal_autocheckpoint must be restored on panic"
        );
        assert_eq!(
            after_sync, prior_sync,
            "synchronous must be restored on panic"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cold_sql_and_warm_fast_catalog_tag_recursive_counts_match_with_overlaps_and_locked_folders()
    {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-tag-rec-counts-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("library.db");
        {
            let db = PhoenixDb::open(&db_path).expect("open");
            let conn = db.conn();
            // Folders: 1 = Public, 2 = Secret (locked).
            conn.execute_batch(
                "INSERT INTO folders (id, name, modified_at_ms) VALUES (1, 'Public', 1);
                 INSERT INTO folders (id, name, modified_at_ms) VALUES (2, 'Secret', 1);
                 -- Tags: 1 (lighting) -> 2 (studio) -> 3 (rim), plus standalone leaf 4 (portrait).
                 INSERT INTO tags (id, name, parent_id) VALUES (1, 'lighting', NULL);
                 INSERT INTO tags (id, name, parent_id) VALUES (2, 'studio', 1);
                 INSERT INTO tags (id, name, parent_id) VALUES (3, 'rim', 2);
                 INSERT INTO tags (id, name, parent_id) VALUES (4, 'portrait', NULL);
                 -- Items: 1..4 active, 5 trashed.
                 INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms, trashed_at_ms) VALUES
                   (1, 'e1', 'direct-parent', 'jpg', 'image', 100, 1, 1, NULL),
                   (2, 'e2', 'overlap-parent-and-grandchild', 'jpg', 'image', 100, 2, 2, NULL),
                   (3, 'e3', 'child-only-and-leaf', 'jpg', 'image', 100, 3, 3, NULL),
                   (4, 'e4', 'locked-grandchild-and-leaf', 'jpg', 'image', 100, 4, 4, NULL),
                   (5, 'e5', 'trashed-child', 'jpg', 'image', 100, 5, 5, 100);
                 INSERT INTO item_folders (item_id, folder_id) VALUES
                   (1, 1), (2, 1), (3, 1), (4, 2);
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES
                   (1, 1, 0, 'user', 1),
                   (2, 1, 0, 'user', 1), (2, 3, 0, 'user', 1),
                   (3, 2, 0, 'user', 1), (3, 4, 0, 'user', 1),
                   (4, 3, 0, 'user', 1), (4, 4, 0, 'user', 1),
                   (5, 2, 0, 'user', 1);",
            )
            .unwrap();
        }

        let lib = LiveLibrary::open(&db_path).expect("live");
        // Cold path (catalog not loaded yet).
        assert!(!lib.is_catalog_ready());
        let cold_all = lib.tag_recursive_counts(&[]);
        let cold_locked = lib.tag_recursive_counts(&[FolderId(2)]);

        // Warm FastCatalog path.
        install_catalog(&lib);
        assert!(lib.is_catalog_ready());
        let warm_all = lib.tag_recursive_counts(&[]);
        let warm_locked = lib.tag_recursive_counts(&[FolderId(2)]);

        assert_eq!(
            cold_all, warm_all,
            "unfiltered cold SQL must match warm FastCatalog"
        );
        assert_eq!(
            cold_locked, warm_locked,
            "locked-folder cold SQL must match warm FastCatalog"
        );

        // Verify exact counts (item 2 carries both `lighting` and `rim` -> counted once for lighting!).
        assert_eq!(cold_all.get(&TagId(1)), Some(&4)); // items 1, 2, 3, 4 (trashed 5 excluded)
        assert_eq!(cold_all.get(&TagId(2)), Some(&3)); // items 2, 3, 4
        assert_eq!(cold_all.get(&TagId(3)), Some(&2)); // items 2, 4
        assert_eq!(cold_all.get(&TagId(4)), Some(&2)); // items 3, 4

        // With folder 2 locked (item 4 excluded):
        assert_eq!(cold_locked.get(&TagId(1)), Some(&3)); // items 1, 2, 3
        assert_eq!(cold_locked.get(&TagId(2)), Some(&2)); // items 2, 3
        assert_eq!(cold_locked.get(&TagId(3)), Some(&1)); // item 2
        assert_eq!(cold_locked.get(&TagId(4)), Some(&1)); // item 3

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn vault_privacy_filters_duplicates_similar_covers_counts_and_random_image() {
        let dir = std::env::temp_dir().join(format!(
            "phoenix-vault-privacy-lib-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("library.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).expect("open");
            db.conn()
                .execute_batch(
                    "INSERT INTO folders (id, name, parent_id, modified_at_ms, eagle_extra_json)
                     VALUES (1, 'Public', NULL, 1, NULL),
                            (2, 'Vault', 1, 1, '{\"password\":\"pw\"}'),
                            (3, 'OnlyVaultParent', NULL, 1, NULL),
                            (4, 'VaultChild', 3, 1, '{\"password\":\"pw\"}');
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, blake3_hash, phash, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES (1, 'E1', 'pub1', 'jpg', 'image', 100, 10, 10, X'AAAA', 12345, 1, 1, NULL),
                            (2, 'E2', 'vault_dup', 'jpg', 'image', 100, 10, 10, X'AAAA', 12345, 2, 2, NULL),
                            (3, 'E3', 'pub_a', 'png', 'image', 200, 20, 20, X'BBBB', 99999, 3, 3, NULL),
                            (4, 'E4', 'pub_b', 'png', 'image', 200, 20, 20, X'BBBB', 99999, 4, 4, NULL),
                            (5, 'E5', 'vault_unhashed', 'webp', 'image', 300, 30, 30, NULL, NULL, 5, 5, NULL);
                     INSERT INTO item_folders (item_id, folder_id)
                     VALUES (1, 1), (2, 2), (3, 1), (4, 1), (5, 4);
                     INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                     VALUES (1, 0, 220, 40, 40, 1.0, 12),
                            (2, 0, 220, 40, 40, 1.0, 12);",
                )
                .unwrap();
        }
        let lib = LiveLibrary::open(&db_path).expect("live");
        let locked = [FolderId(2), FolderId(4)];

        // 1. Exact duplicate scan drops pub1+vault_dup (< 2 unlocked), keeps pub_a+pub_b.
        let exact = lib.find_duplicate_groups_excluding(50, &locked);
        assert_eq!(exact.len(), 1);
        let ids: Vec<u32> = exact[0].members.iter().map(|m| m.id.0).collect();
        assert_eq!(ids, vec![3, 4]);

        // 2. Near-duplicate scan drops pub1+vault_dup, keeps pub_a+pub_b.
        let similar = lib.find_similar_groups_excluding(4, 50, &locked);
        assert_eq!(similar.len(), 1);
        let sim_ids: Vec<u32> = similar[0].members.iter().map(|m| m.id.0).collect();
        assert_eq!(sim_ids, vec![3, 4]);
        assert_eq!(
            lib.count_unhashed_images_excluding(&locked),
            0,
            "vault unhashed image excluded"
        );
        assert_eq!(lib.count_unhashed_images_excluding(&[]), 1);

        // 3. Item detail refuses locked items and excludes locked similar matches (cold & warm).
        assert!(
            lib.get_item_detail_excluding(ItemId(2), &locked)
                .unwrap()
                .is_none()
        );
        let (_, cold_extra) = lib
            .get_item_detail_excluding(ItemId(1), &locked)
            .unwrap()
            .expect("public item");
        assert!(cold_extra.similar_items.is_empty());
        assert_eq!(cold_extra.similar_more_count, 0);

        install_catalog(&lib);
        let (_, warm_extra) = lib
            .get_item_detail_excluding(ItemId(1), &locked)
            .unwrap()
            .expect("public item");
        assert!(warm_extra.similar_items.is_empty());
        assert_eq!(warm_extra.similar_more_count, 0);

        // 4. Counts & extensions exclude locked items.
        let counts = lib.library_counts_excluding(&locked);
        assert_eq!(counts.total_items, 3);
        let exts = lib.list_extensions_excluding(&locked);
        assert!(!exts.iter().any(|(ext, _)| ext == "webp"));

        // 5. Random image never picks locked items (2 or 5).
        for seed in 0..100u64 {
            let picked = lib.random_live_image(seed, &locked).expect("public image");
            assert!(
                [ItemId(1), ItemId(3), ItemId(4)].contains(&picked),
                "picked locked item {picked:?}"
            );
        }

        // 6. Parent folder cover never borrows from locked child folder.
        let parent_cands = lib
            .with_fresh_catalog(|cat| cat.cover_candidate_ids_excluding(FolderId(3), 4, &locked))
            .unwrap();
        assert!(parent_cands.is_empty());

        // 7. Read-only mode skips palette & phash backfill writes.
        lib.set_read_only_mode(true);
        assert_eq!(lib.backfill_palette_keys(100).unwrap(), 0);
        assert!(lib.backfill_phash_step(0, 100).unwrap().is_none());

        let _ = std::fs::remove_dir_all(dir);
    }
}
