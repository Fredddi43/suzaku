//! Fast incremental Eagle → Suzaku sync and the live background Eagle watcher.
//!
//! Everything here is strictly read-only on the adopted Eagle `.library`: it reads the root
//! `metadata.json`, `mtime.json` and `images/<id>.info/metadata.json`, and writes only to
//! Suzaku's own SQLite database (bookkeeping included: the watermark and the folder ids seen so
//! far live in `schema_meta`, so restoring a database backup restores them with it).
//!
//! **Change detection.** Eagle's `mtime.json` maps item id → the item's `lastModified` (last
//! metadata save, ms), plus an `"all"` count key. That is *not* the `mtime` Suzaku stores in `items.modified_at_ms` (the source file's
//! mtime, which Suzaku also bumps on local edits), so comparing the two would flag ~1.1M items on
//! every pass. Instead a per-database watermark (`schema_meta.eagle_sync_watermark`, the highest
//! `lastModified` already ingested) gates the delta:
//!
//! - **new**: an id in `mtime.json` (or `images/*.info` in the fallback scan) that is neither in
//!   `items` nor tombstoned in `deleted_items`;
//! - **modified**: an id already in `items` whose `mtime.json` value (or `metadata.json` file
//!   mtime in the fallback scan) is above the watermark.
//!
//! Before writing, each delta item's parsed `lastModified` is compared with the one stored in
//! `eagle_extra_json`, so re-reading an item that did not change writes nothing. An item whose
//! `mtime.json` stamp is *above* the `lastModified` its `metadata.json` still shows is a torn
//! read (Eagle updated the index first): it is retried, and the watermark is not advanced past
//! it. The retry is bounded: a stamp older than [`TORN_GRACE_MS`] is accepted as it is.
//!
//! A full pass keeps its working state between passes ([`SyncCache`]: the known and tombstoned
//! ids, and the size + mtime of `mtime.json` / the root `metadata.json` it last handled), so a
//! pass over an unchanged library parses nothing, and a pass over a changed one never rebuilds
//! the 1.5M-id set. The cache is only a candidate filter: every write re-checks the database
//! inside its own transaction.
//!
//! **What Suzaku keeps.** Folder rows are matched by `eagle_id` (ids never renumber); pinned
//! state, covers, descriptions and colours (keyed by folder id) are never overwritten, and an
//! Eagle rename only applies when Eagle's `modificationTime` is newer than the local row. Items
//! keep `favourite`, `seen`, content rating, hashes, local tag and folder edits, and manual
//! positions of retained memberships. Eagle `smartFolders` become Suzaku
//! Smart Folder presets through `phoenix_eagle::smart_folders` whenever the root file is
//! re-read: new folders are added, edited ones updated, and presets renamed or deleted in Suzaku
//! stay that way (see that module for the rules and what cannot be translated).
//!
//! **Fields edited in Suzaku win.** The name, star rating, annotation, URL and trash state can
//! be edited in Suzaku too. A database trigger (schema v6) records, per item, which of them any
//! Suzaku writer changed (`items.suzaku_edited`: [`EDIT_NAME`] …); an Eagle `lastModified` bump
//! only replaces the fields Suzaku has not edited, and an edited field stays Suzaku's from then
//! on. The sync itself never sets those bits (it rewrites the mask in the same transaction as
//! its own update). Edits made before the v6 migration are not tracked.
//!
//! **Deletions.** Eagle's `isDeleted` (trash / restore) is mirrored into Suzaku's trash unless
//! the user changed the trash state in Suzaku. An item whose `images/<id>.info` folder is gone
//! from the library (Eagle emptied its trash) is moved to Suzaku's trash and flagged
//! [`EDIT_MISSING`] — never hard-deleted by the sync, and always recoverable:
//!
//! - A forced pass re-checks every item flagged missing and restores it when its folder is
//!   back (the stamp in `mtime.json` need not have moved); the watcher restores it as soon as the
//!   folder reappears.
//! - Absence is established by a real enumeration of `images/` (one `readdir`, cancellable,
//!   skipped while the directory's signature is unchanged), then confirmed with a `stat` that
//!   must fail with *file not found* — "not in `mtime.json`" never counts, and the ambiguous
//!   answers (Windows maps a missing drive or share to the same `NotFound` kind) are *unknown*.
//! - Only items that came from Eagle are trashed, only while the library is positively readable,
//!   and at most [`MISSING_BUDGET`] per [`MISSING_WINDOW`] across every pass (watcher batches and
//!   full passes share it). A large Eagle delete is mirrored through that budget, window by
//!   window: what is left waits in `MissingState::pending` and is worked through by later forced
//!   passes without listing `images/` again. Only a library that lost 90% and more of its
//!   Eagle items at once (moved, or unreadable) trashes nothing. Only items the sync may trash
//!   (Eagle-origin, trash state not edited by the user) count and cost anything.
//! - Emptying Suzaku's trash and its 30-day purge delete the trash the user made and the items
//!   flagged missing here (their Eagle files are gone), and leave only Eagle's own trash that is
//!   still in the library alone (`phoenix_db::items::PURGEABLE_TRASH_SQL`). The re-importable
//!   tombstone (schema v8) a purged flagged item leaves brings it back when it turns up live in
//!   the library again. Only trash the user created (the trash edit bit) leaves a hard tombstone.
//!
//! Folders deleted in Eagle are not removed here, and Eagle folders deleted in Suzaku are not
//! re-created (`schema_meta` records the Eagle folder ids already seen).
//!
//! **Cancellation.** Every pass takes a cancel token that is checked between chunks and again
//! right after the database lock is taken, so turning Read-Only Mode on (or switching library)
//! stops the writes at once; a chunk already past that check still commits. A cancelled pass
//! writes no watermark and reports nothing.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use phoenix_core::{EagleId, Folder, FolderId, ItemId, TagId};
use phoenix_db::PhoenixDb;
use phoenix_db::folders::upsert_folders_in_tx;
use phoenix_db::items::adoption::write_adopted_chunk_in_tx;
use phoenix_eagle::parser::{EagleItemMetadata, parse_item_metadata_bytes, to_phoenix_item};
use phoenix_eagle::root_meta::{
    FlattenedEagleRoot, flatten_root_metadata, read_root_with_digest, remember_root,
};
use phoenix_eagle::smart_folders::{SmartFolderImport, import_smart_folders};
use rayon::prelude::*;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::de::{Deserializer, MapAccess, Visitor};

use super::{LiveLibrary, now_ms, open_read_only};

mod watch;

pub use watch::{EagleDelivery, EagleWatcherHandle, WatcherState, start_eagle_watcher};

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

// Test hook: runs on the pass's thread after every chunk written.
#[cfg(test)]
thread_local! {
    static AFTER_CHUNK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

// Test hook: runs right after the watermark write committed (another process "commits" here).
#[cfg(test)]
thread_local! {
    static AFTER_OWN_COMMIT: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Delta items are written in transactions of at most this many items, so the database lock is
/// released between chunks and UI edits never wait behind a huge pass. File parsing happens
/// before the lock is taken; the transaction does indexed point lookups and writes only.
const SYNC_CHUNK: usize = 100;

pub use phoenix_db::items::adoption::{
    EDIT_ANNOTATION, EDIT_MISSING, EDIT_NAME, EDIT_RATING, EDIT_TRASH, EDIT_URL,
};
/// Set while Suzaku has comment changes (migration 0018) that Sync to Eagle has not written yet.
/// The import keeps those comments as Suzaku has them and takes Eagle's others; Sync to Eagle
/// clears the bit once nothing is pending.
pub const EDIT_COMMENTS: i64 = phoenix_db::comments::EDIT_COMMENTS;
/// The bits the user's edits set.
const EDIT_USER_BITS: i64 =
    EDIT_NAME | EDIT_RATING | EDIT_ANNOTATION | EDIT_URL | EDIT_TRASH | EDIT_COMMENTS;

/// An `mtime.json` stamp above the item's `lastModified` counts as a torn read only while the
/// stamp is this recent; after that the item is ingested as it is, so a permanently-ahead stamp
/// can never pin the watermark.
const TORN_GRACE_MS: i64 = 2 * 60 * 1000;

/// At most this many items are trashed as missing per [`MISSING_WINDOW`], across every pass
/// (full passes and the watcher's targeted ones share the budget). The rest waits for a later
/// forced pass.
const MISSING_BUDGET: usize = 5_000;
/// The span the [`MISSING_BUDGET`] is counted over.
const MISSING_WINDOW: Duration = Duration::from_secs(10 * 60);
/// While `images/` is busy (Eagle importing: its modification time never settles) it is listed
/// at most this often, however many forced passes ask — a listing reads 1.5M directory entries.
/// An earlier one is allowed only when the last pass left something undone.
#[cfg(not(test))]
const BUSY_RELIST_AFTER: Duration = Duration::from_secs(2 * 60);
/// Tests run many forced passes right after writing to `images/`; the guard has its own test
/// (it sets [`MissingState::busy_relist_after`]).
#[cfg(test)]
const BUSY_RELIST_AFTER: Duration = Duration::ZERO;
/// The `images/` listing is repeated at least this often even when the directory's signature
/// did not change (some filesystems keep unreliable directory timestamps).
const IMAGES_RELIST_AFTER: Duration = Duration::from_secs(60 * 60);

/// A file signature is only trusted for skipping a re-parse when the file was last written at
/// least this long before it was read (coarse filesystem timestamps could hide a rewrite).
const SIG_SETTLE: Duration = Duration::from_secs(3);

const META_WATERMARK: &str = "eagle_sync_watermark";
const META_ROOT_SIG: &str = "eagle_sync_root_sig";
const META_MTIME_SIG: &str = "eagle_sync_mtime_sig";
const META_IMAGES_SIG: &str = "eagle_sync_images_sig";
const META_SEEN_FOLDERS: &str = phoenix_db::folders::META_SEEN_FOLDERS;

/// What one sync pass changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EagleSyncReport {
    /// Items inserted (new in Eagle).
    pub added: usize,
    /// Existing items rewritten because Eagle changed them.
    pub updated: usize,
    /// Folder and tag-group rows inserted or updated from the root `metadata.json`.
    pub folders_synced: usize,
    /// Delta ids that could not be ingested (missing/unreadable `metadata.json`, or deleted in
    /// Suzaku).
    pub skipped: usize,
    /// Items moved to the trash because Eagle deleted them (their folder is gone).
    pub trashed: usize,
    /// Tags created for the new items (the tag catalog changed).
    pub new_tags: usize,
    /// Smart Folder presets added or updated from Eagle smart folders.
    pub smart_folders: usize,
    /// Eagle smart-folder rules (or whole folders) the last import could not translate.
    pub smart_folder_issues: usize,
    /// The pass was cancelled before it finished.
    pub cancelled: bool,
}

impl EagleSyncReport {
    pub fn has_changes(&self) -> bool {
        self.added > 0
            || self.updated > 0
            || self.folders_synced > 0
            || self.trashed > 0
            || self.new_tags > 0
            || self.smart_folders > 0
            // An Eagle smart folder that cannot be imported at all changes no preset, but the
            // UI must still hear of it (toast, Smart Folders header tooltip).
            || self.smart_folder_issues > 0
    }

    /// The folder tree or tag catalog changed (not only item rows).
    pub fn structure_changed(&self) -> bool {
        self.folders_synced > 0 || self.new_tags > 0
    }

    pub(crate) fn absorb(&mut self, other: EagleSyncReport) {
        self.added += other.added;
        self.updated += other.updated;
        self.folders_synced += other.folders_synced;
        self.skipped += other.skipped;
        self.trashed += other.trashed;
        self.new_tags += other.new_tags;
        self.smart_folders += other.smart_folders;
        self.smart_folder_issues += other.smart_folder_issues;
        self.cancelled |= other.cancelled;
    }
}

/// A finished pass: what it changed, plus the ids it could not ingest yet (unreadable or torn
/// `metadata.json`) so the live watcher can retry them.
#[derive(Debug, Clone, Default)]
pub struct PassResult {
    pub report: EagleSyncReport,
    pub retry: Vec<String>,
}

/// One delta candidate: the Eagle id plus the change stamp that selected it (`mtime.json`
/// value or `metadata.json` file mtime), used to advance the watermark.
#[derive(Debug, Clone)]
struct Candidate {
    eagle_id: String,
    stamp: Option<i64>,
    /// `true` when the id is already in `items` (a modification, not an addition).
    existing: bool,
}

/// Whether an item's `images/<id>.info` folder exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirState {
    Present,
    /// Positively `NotFound`.
    Gone,
    /// Any other answer (permission, I/O error, drive trouble): never treated as gone.
    Unknown,
}

/// One candidate with its parsed `metadata.json`.
struct Parsed<'a> {
    candidate: &'a Candidate,
    meta: Option<EagleItemMetadata>,
    /// Only probed when `meta` is `None`.
    dir: DirState,
}

/// Outcome of ingesting one chunk.
#[derive(Default)]
struct ChunkOutcome {
    report: EagleSyncReport,
    /// Smallest stamp of an existing item that failed to ingest (caps the watermark).
    min_failed_stamp: Option<i64>,
    /// `(item id, eagle id, name, ext)` of every row written, for cache invalidation.
    touched: Vec<(ItemId, String, String, String)>,
    /// Folders whose membership changed.
    folders: Vec<FolderId>,
    /// Ids that could not be ingested yet (retry later).
    retry: Vec<String>,
    /// Hard-tombstoned ids met while ingesting (for the id cache).
    tombstoned: Vec<String>,
    /// Re-importable tombstones whose item is in Eagle's trash (for the id cache).
    soft_tombstoned: Vec<String>,
    /// Eagle ids of items that were inserted.
    inserted: Vec<String>,
    /// Items trashed as missing (their caches go stale, their rows were not rewritten).
    invalidate: Vec<ItemId>,
    /// Existing items that looked gone but were not trashed by the ingest (the burst budget used
    /// up or an implausible share of the chunk vanished): they join `MissingState::pending`.
    held_gone: Vec<String>,
    /// Ids the missing-item check found can never be trashed as missing (not from Eagle, or the
    /// user changed their trash state): the id cache stops looking at them.
    never_missing: Vec<String>,
    /// Ids the missing-item check found have no row any more (purged since the id cache was
    /// read): the id cache forgets them.
    no_row: Vec<String>,
    /// A listed id had no folder yet (the index ran ahead of the import): the index must be
    /// read again next time even if its file did not change.
    unsettled: bool,
    cancelled: bool,
}

impl ChunkOutcome {
    fn absorb(&mut self, other: ChunkOutcome) {
        self.report.absorb(other.report);
        self.min_failed_stamp = match (self.min_failed_stamp, other.min_failed_stamp) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.touched.extend(other.touched);
        self.folders.extend(other.folders);
        self.retry.extend(other.retry);
        self.tombstoned.extend(other.tombstoned);
        self.soft_tombstoned.extend(other.soft_tombstoned);
        self.inserted.extend(other.inserted);
        self.invalidate.extend(other.invalidate);
        self.held_gone.extend(other.held_gone);
        self.never_missing.extend(other.never_missing);
        self.no_row.extend(other.no_row);
        self.unsettled |= other.unsettled;
        self.cancelled |= other.cancelled;
    }
}

// ── Shared per-database state ───────────────────────────────────────────────────────────

/// The sync gate of the database at `db_path`: every `LiveLibrary` open on the same file (the
/// window's, or a second object after a library switch A→B→A) shares one, so two passes over
/// one database never overlap inside this process.
pub(super) fn gate_for(db_path: &Path) -> Arc<Mutex<()>> {
    static GATES: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let key = std::fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
    let mut gates = GATES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(Mutex::new(()));
    gates.insert(key, Arc::downgrade(&gate));
    gate
}

/// Size + modification time of a file, to tell whether it changed between passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSig {
    len: u64,
    modified: SystemTime,
}

impl FileSig {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
        })
    }

    /// The signature when it is safe to trust for skipping a later re-parse (the file settled
    /// before it was read), else `None`.
    fn trusted(path: &Path) -> Option<Self> {
        let sig = Self::of(path)?;
        let age = SystemTime::now().duration_since(sig.modified).ok()?;
        (age >= SIG_SETTLE).then_some(sig)
    }

    fn encode(&self) -> Option<String> {
        let d = self.modified.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        Some(format!("{}:{}:{}", self.len, d.as_secs(), d.subsec_nanos()))
    }

    fn decode(raw: &str) -> Option<Self> {
        let mut parts = raw.trim().split(':');
        let len: u64 = parts.next()?.parse().ok()?;
        let secs: u64 = parts.next()?.parse().ok()?;
        let nanos: u32 = parts.next()?.parse().ok()?;
        if parts.next().is_some() || nanos >= 1_000_000_000 {
            return None;
        }
        Some(Self {
            len,
            modified: SystemTime::UNIX_EPOCH + Duration::new(secs, nanos),
        })
    }
}

/// Settled signatures of the three Eagle inputs last persisted to `schema_meta`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PersistedSigs {
    root: Option<FileSig>,
    mtime: Option<FileSig>,
    images: Option<FileSig>,
}

/// How aggressively a full delta pass inspects unchanged files and `images/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncPassMode {
    /// Explicit user "Sync from Eagle" click or periodic watcher reconcile (`force = true`).
    Forced,
    /// Live watcher incremental pass (`force = false`): skips unchanged index files; does not
    /// list `images/` unless `mtime.json` is absent.
    Incremental,
    /// Launch auto-sync (`force = false`): skips all scans when `metadata.json`, `mtime.json`,
    /// and `images/` all match their persisted signatures; when `images/` changed or has no
    /// persisted signature yet, also checks `images/` for removed or restored `.info` folders.
    Launch,
}

/// A set of Eagle ids.
type IdSet = HashSet<Box<str>>;

/// Working state a full pass keeps for the next one. Behind the sync gate; never read by
/// anything else.
#[derive(Default)]
pub(crate) struct SyncCache {
    /// Every `items.eagle_id`, loaded once and kept current as passes write.
    known: Option<HashSet<Box<str>>>,
    /// Ids the sync can never trash as missing: items that did not come from Eagle (Suzaku
    /// uploads and imports: no stored Eagle JSON, no `lastModified`) and items whose trash
    /// state the user edited. Their folders are not under `images/` or are the user's call, so
    /// they are never "missing".
    local_only: HashSet<Box<str>>,
    /// Hard tombstones (deleted in Suzaku by the user) that are not live items.
    tombstones: HashSet<Box<str>>,
    /// Re-importable tombstones whose item Eagle still has in *its* trash: not read again until
    /// Eagle touches them (kept in memory only; a restart reads them once more).
    soft_tombstones: HashSet<Box<str>>,
    /// `mtime.json` as of the last pass that handled all of it.
    mtime_sig: Option<FileSig>,
    /// The root `metadata.json` as of the last pass that synced it.
    root_sig: Option<FileSig>,
    /// `images/` as of the last clean pass that verified absence/restores against disk.
    images_sig: Option<FileSig>,
    /// Last signature triple persisted to `schema_meta` (avoids redundant bookkeeping commits).
    persisted: PersistedSigs,
    /// `true` once persisted signatures were loaded from `schema_meta` (or invalidated).
    meta_loaded: bool,
    /// Bookkeeping of the missing-item detection.
    missing: MissingState,
}

/// What the missing-item detection remembers between passes.
#[derive(Default)]
pub(crate) struct MissingState {
    /// `images/` as of the last listing; while it is unchanged nothing new can be gone.
    images_sig: Option<FileSig>,
    listed_at: Option<Instant>,
    /// Shortest span between two listings while `images/` is being written to (its signature
    /// never settles): `None` means [`BUSY_RELIST_AFTER`]. Tests shorten it.
    busy_relist_after: Option<Duration>,
    /// Ids found positively gone that are not trashed yet (the burst budget ran out, or too
    /// large a share of the library vanished at once, or an ingest held them back). The next forced pass works through them
    /// without listing `images/` again while it is unchanged.
    pending: Vec<String>,
    guard: MissingGuard,
    /// Size of the vanished set last warned about (one log line per distinct set).
    warned: usize,
    stats: SyncStats,
}

/// Counters of the expensive work a pass did (tests assert on them).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SyncStats {
    /// `stat`s of `images/<id>.info` folders.
    pub probes: usize,
    /// Full listings of `images/`.
    pub listings: usize,
    /// Full parses of `mtime.json`.
    pub mtime_parses: usize,
}

/// The burst-wide cap on items trashed as missing: [`MISSING_BUDGET`] per [`MISSING_WINDOW`].
#[derive(Debug, Default)]
pub(crate) struct MissingGuard {
    window_start: Option<Instant>,
    used: usize,
}

impl MissingGuard {
    /// How many more items may be trashed as missing right now.
    pub(crate) fn remaining(&mut self, now: Instant) -> usize {
        match self.window_start {
            Some(start) if now.saturating_duration_since(start) < MISSING_WINDOW => {}
            _ => {
                self.window_start = Some(now);
                self.used = 0;
            }
        }
        MISSING_BUDGET.saturating_sub(self.used)
    }

    pub(crate) fn consume(&mut self, n: usize, now: Instant) {
        let _ = self.remaining(now);
        self.used = self.used.saturating_add(n);
    }
}

impl SyncCache {
    /// Drops the id sets (and the file signatures that vouch for them) after rows were deleted
    /// outside the sync; the burst budget and the ids waiting to be trashed are kept.
    fn forget_ids(&mut self) {
        self.known = None;
        self.local_only.clear();
        self.tombstones.clear();
        self.soft_tombstones.clear();
        self.mtime_sig = None;
        self.root_sig = None;
        self.images_sig = None;
        self.meta_loaded = true;
    }

    fn apply(&mut self, outcome: &ChunkOutcome) {
        if let Some(known) = &mut self.known {
            for id in &outcome.inserted {
                known.insert(id.as_str().into());
            }
        }
        for id in &outcome.tombstoned {
            if let Some(known) = &mut self.known {
                known.remove(id.as_str());
            }
            self.tombstones.insert(id.as_str().into());
        }
        for id in &outcome.soft_tombstoned {
            if let Some(known) = &mut self.known {
                known.remove(id.as_str());
            }
            self.soft_tombstones.insert(id.as_str().into());
        }
        for (_, eagle_id, ..) in &outcome.touched {
            self.soft_tombstones.remove(eagle_id.as_str());
        }
        for id in &outcome.never_missing {
            self.local_only.insert(id.as_str().into());
        }
        if let Some(known) = &mut self.known {
            for id in &outcome.no_row {
                known.remove(id.as_str());
            }
        }
    }
}

/// Coalesces `FastCatalog` rebuilds across a burst of sync writes: a write only marks the
/// catalog dirty; the rebuild starts when the burst settled, or at most every
/// [`Self::MIN_REBUILD_INTERVAL`] while writes keep coming. In between, a catalog made stale by
/// the sync is held (the grid answers from SQLite) instead of being dropped and rebuilt at the
/// next query.
#[derive(Default)]
pub(crate) struct CatalogRefresh {
    state: Mutex<RefreshState>,
    /// Folders whose direct item counts a sync may have changed since the last delivery.
    dirty_folders: Mutex<BTreeSet<FolderId>>,
}

#[derive(Default)]
struct RefreshState {
    dirty: bool,
    last_build: Option<Instant>,
}

impl CatalogRefresh {
    pub(crate) const MIN_REBUILD_INTERVAL: Duration = Duration::from_secs(20);

    fn mark_dirty(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
    }

    /// `true` while a catalog made stale by sync writes should be kept (not dropped and rebuilt
    /// at the next query).
    pub(crate) fn holds_catalog(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.dirty
            && state
                .last_build
                .is_some_and(|t| t.elapsed() < Self::MIN_REBUILD_INTERVAL)
    }

    #[cfg(test)]
    fn is_dirty(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).dirty
    }

    /// Claims the right to rebuild now: `true` (and clears `dirty`) when the catalog is dirty
    /// and either `force` is set or the rebuild interval elapsed.
    fn take_due(&self, force: bool) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let due = state.dirty
            && (force
                || state
                    .last_build
                    .is_none_or(|t| t.elapsed() >= Self::MIN_REBUILD_INTERVAL));
        if due {
            state.dirty = false;
            state.last_build = Some(Instant::now());
        }
        due
    }

    #[cfg(not(test))]
    fn restore_dirty(&self) {
        self.mark_dirty();
    }
}

impl LiveLibrary {
    /// The adopted Eagle `.library` root, when one is recorded and present on disk. Touches
    /// the disk (`is_dir`, which can wait on a sleeping USB drive): never call it from the UI
    /// thread — use [`Self::library_root`] to ask whether one is recorded.
    pub fn library_root_path(&self) -> Option<&Path> {
        self.library_root.as_deref().filter(|root| root.is_dir())
    }

    fn reachable_root(&self) -> Result<PathBuf, String> {
        self.library_root_path()
            .map(Path::to_path_buf)
            .ok_or_else(|| "no Eagle library is adopted or it is not reachable".to_string())
    }

    /// Incremental read-only sync from the adopted Eagle library: root folders and tag groups
    /// first, then only the items Eagle added or changed since the last pass (detected from
    /// `mtime.json`, or an `images/*.info` scan when that file is missing). Blocking; run it off
    /// the UI thread.
    pub fn sync_from_eagle(&self) -> Result<EagleSyncReport, String> {
        self.sync_from_eagle_cancellable(&AtomicBool::new(false))
    }

    /// [`Self::sync_from_eagle`] that stops (between chunks) once `cancel` is set.
    pub fn sync_from_eagle_cancellable(
        &self,
        cancel: &AtomicBool,
    ) -> Result<EagleSyncReport, String> {
        let result = self.sync_from_eagle_pass_mode(cancel, SyncPassMode::Forced)?;
        self.flush_catalog(true, cancel);
        Ok(result.report)
    }

    /// Launch auto-sync: incremental pass that exits immediately when `metadata.json`,
    /// `mtime.json`, and `images/` all match their last persisted signatures in `schema_meta`,
    /// and otherwise syncs only what changed (including `images/` absence/restore checks when
    /// `images/` changed while Suzaku was closed). Stops between chunks once `cancel` is set.
    pub fn sync_from_eagle_launch_cancellable(
        &self,
        cancel: &AtomicBool,
    ) -> Result<EagleSyncReport, String> {
        let result = self.sync_from_eagle_pass_mode(cancel, SyncPassMode::Launch)?;
        self.flush_catalog(true, cancel);
        Ok(result.report)
    }

    /// One full delta pass. `force` ignores the cached `mtime.json` / `metadata.json`
    /// signatures (the periodic reconcile). The catalog is only marked dirty; the caller
    /// decides when to rebuild ([`Self::flush_catalog`]).
    pub(crate) fn sync_from_eagle_pass(
        &self,
        cancel: &AtomicBool,
        force: bool,
    ) -> Result<PassResult, String> {
        let mode = if force {
            SyncPassMode::Forced
        } else {
            SyncPassMode::Incremental
        };
        self.sync_from_eagle_pass_mode(cancel, mode)
    }

    fn sync_from_eagle_pass_mode(
        &self,
        cancel: &AtomicBool,
        mode: SyncPassMode,
    ) -> Result<PassResult, String> {
        let force = mode == SyncPassMode::Forced;
        let root = self.reachable_root()?;
        let gate = Arc::clone(&self.eagle_sync_gate);
        let _gate = gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut cache = self
            .eagle_sync_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.eagle_cache_stale.swap(false, Ordering::AcqRel) {
            cache.forget_ids();
        }
        let mut result = PassResult::default();
        if is_cancelled(cancel, &mut result.report) {
            return Ok(result);
        }
        let (watermark, loaded_sigs) = self.ensure_watermark_and_sigs(!cache.meta_loaded)?;
        if let Some(sigs) = loaded_sigs {
            cache.root_sig = sigs.root;
            cache.mtime_sig = sigs.mtime;
            cache.images_sig = sigs.images;
            cache.persisted = sigs;
            cache.meta_loaded = true;
        }

        let mut folders_changed = false;
        let flat = match self.sync_root_meta(&root, force, &mut cache, cancel) {
            Ok(RootSync {
                written,
                flat,
                smart,
            }) => {
                result.report.folders_synced += written;
                result.report.note_smart_folders(&smart);
                folders_changed = written > 0;
                flat
            }
            // A missing or mid-write root file must not block item sync.
            Err(_) => None,
        };
        if is_cancelled(cancel, &mut result.report) {
            self.after_write(&ChunkOutcome::default(), folders_changed, cancel);
            return Ok(result);
        }

        let mtime_path = root.join("mtime.json");
        let mtime_sig_now = FileSig::of(&mtime_path);
        let images_path = root.join("images");
        let images_sig_now = FileSig::of(&images_path);
        let mtime_unchanged = mtime_sig_now.is_some() && cache.mtime_sig == mtime_sig_now;
        let images_unchanged = images_sig_now.is_some() && cache.images_sig == images_sig_now;
        let skip_items = match mode {
            SyncPassMode::Forced => false,
            SyncPassMode::Incremental => {
                mtime_unchanged && (cache.known.is_some() || images_unchanged)
            }
            SyncPassMode::Launch => mtime_unchanged && images_unchanged,
        };
        if skip_items {
            // Nothing in the index (or `images/` for launch sync) changed since a clean pass.
            self.after_write(&ChunkOutcome::default(), folders_changed, cancel);
            self.persist_sync_sigs(&mut cache)?;
            return Ok(result);
        }
        let trusted_mtime_sig = FileSig::trusted(&mtime_path);
        let trusted_images_sig = FileSig::trusted(&images_path);

        if cache.known.is_none() {
            let (known, tombstones, local_only) = self.load_known_eagle_ids()?;
            cache.known = Some(known);
            cache.tombstones = tombstones;
            cache.local_only = local_only;
        }
        cache.missing.stats.mtime_parses += 1;
        let scan = {
            let known = cache.known.as_ref().expect("loaded above");
            scan_library(
                &root,
                known,
                &cache.tombstones,
                &cache.soft_tombstones,
                &cache.local_only,
                watermark,
            )
        };
        let scan = match scan {
            // Eagle is rewriting it (1-4 s on a big library): skip the item delta rather than
            // sweep the whole disk; the watcher's next `mtime.json` event retries.
            LibraryScan::Unreadable => {
                self.after_write(&ChunkOutcome::default(), folders_changed, cancel);
                return Ok(result);
            }
            LibraryScan::Delta(scan) => scan,
        };
        result.report.skipped += scan.tombstoned;
        let max_stamp = scan.candidates.iter().filter_map(|c| c.stamp).max();
        let mut candidates = scan.candidates;

        let mut outcome = ChunkOutcome::default();
        // Eagle emptied its trash (or the user did): items whose folder is gone — and the items
        // trashed earlier for that reason whose folder is back. Forced passes always check, and
        // launch auto-sync checks whenever `images/` changed since the last clean pass (since the
        // live watcher was not running while Suzaku was closed). One `images/` listing answers
        // both questions and is skipped when `images/` is unchanged.
        let check_missing = force || (mode == SyncPassMode::Launch && !images_unchanged);
        let mut missing_verified = false;
        if check_missing || scan.source == ScanSource::DirScan {
            let flagged = if check_missing {
                self.load_flagged_missing()
            } else {
                HashSet::new()
            };
            let found = {
                let SyncCache {
                    known,
                    local_only,
                    missing,
                    ..
                } = &mut *cache;
                let known = known.as_ref().expect("loaded above");
                find_gone(
                    &root,
                    known,
                    local_only,
                    &flagged,
                    &scan.presence,
                    missing,
                    cancel,
                    check_missing,
                )
            };
            if cancel.load(Ordering::Acquire) {
                // What the look found but nobody acted on waits for the next pass.
                cache.missing.pending = found.gone;
                result.report.cancelled = true;
                self.after_write(&outcome, folders_changed, cancel);
                return Ok(result);
            }
            missing_verified = found.verified;
            // Folder back: the ingest restores the item even if its stamp never moved.
            let listed: HashSet<String> = candidates.iter().map(|c| c.eagle_id.clone()).collect();
            candidates.extend(
                found
                    .restored
                    .into_iter()
                    .filter(|id| !listed.contains(id))
                    .map(|eagle_id| Candidate {
                        eagle_id,
                        stamp: None,
                        existing: true,
                    }),
            );
            let gone = found.gone;
            if !gone.is_empty() {
                // Only items that can be trashed as missing count towards the library's size.
                let population = cache
                    .known
                    .as_ref()
                    .map_or(0, HashSet::len)
                    .saturating_sub(cache.local_only.len());
                match self.trash_missing(&root, &gone, population, &mut cache.missing, cancel) {
                    Ok(missing) => {
                        cache.apply(&missing);
                        outcome.absorb(missing);
                    }
                    Err(e) => {
                        missing_verified = false;
                        eprintln!("suzaku: Eagle missing-item check failed: {e}");
                    }
                }
            }
        }

        let ingested = self.ingest(
            &root,
            &candidates,
            flat.as_ref(),
            cancel,
            &mut cache.missing,
        )?;
        cache.apply(&ingested);
        outcome.absorb(ingested);
        result.report.absorb(outcome.report);
        result.retry = std::mem::take(&mut outcome.retry);
        if outcome.cancelled || cancel.load(Ordering::Acquire) {
            result.report.cancelled = true;
            self.after_write(&outcome, folders_changed, cancel);
            return Ok(result);
        }
        self.after_write(&outcome, folders_changed, cancel);

        // Advance the watermark past everything seen, but never past an existing item that
        // failed to ingest (it is retried on the next pass; new ids are retried anyway).
        let new_watermark = max_stamp.and_then(|max_stamp| {
            let capped = match outcome.min_failed_stamp {
                Some(failed) => max_stamp.min(failed.saturating_sub(1)),
                None => max_stamp,
            };
            (capped > watermark).then_some(capped)
        });
        // Only a pass that handled everything may let the next one skip the parse.
        let clean = outcome.min_failed_stamp.is_none()
            && result.retry.is_empty()
            && !outcome.unsettled
            && !matches!(scan.source, ScanSource::DirScan);
        cache.mtime_sig = if clean { trusted_mtime_sig } else { None };
        if check_missing || matches!(scan.source, ScanSource::DirScan) {
            cache.images_sig = if clean && missing_verified && cache.missing.pending.is_empty() {
                trusted_images_sig
            } else {
                None
            };
        }
        let desired = PersistedSigs {
            root: cache.root_sig,
            mtime: cache.mtime_sig,
            images: cache.images_sig,
        };
        if new_watermark.is_some() || desired != cache.persisted {
            self.write_sync_bookkeeping(new_watermark, Some(desired))?;
            cache.persisted = desired;
        }
        Ok(result)
    }

    /// Targeted sync of specific Eagle ids (the live watcher's path): parses only
    /// `images/<id>.info/metadata.json` for each id, with indexed point lookups only — no
    /// `mtime.json`, no full-table scans. `sync_root_meta` also re-syncs folders and tag
    /// groups from the root `metadata.json` first.
    pub fn sync_eagle_ids(
        &self,
        eagle_ids: &[String],
        sync_root_meta: bool,
    ) -> Result<EagleSyncReport, String> {
        let cancel = AtomicBool::new(false);
        let result = self.sync_eagle_ids_pass(eagle_ids, sync_root_meta, &cancel)?;
        self.flush_catalog(true, &cancel);
        Ok(result.report)
    }

    /// [`Self::sync_eagle_ids`] without the catalog flush, cancellable, reporting the ids that
    /// need another try.
    pub(crate) fn sync_eagle_ids_pass(
        &self,
        eagle_ids: &[String],
        sync_root_meta: bool,
        cancel: &AtomicBool,
    ) -> Result<PassResult, String> {
        let root = self.reachable_root()?;
        let gate = Arc::clone(&self.eagle_sync_gate);
        let _gate = gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut cache = self
            .eagle_sync_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.eagle_cache_stale.swap(false, Ordering::AcqRel) {
            cache.forget_ids();
        }
        let mut result = PassResult::default();
        if is_cancelled(cancel, &mut result.report) {
            return Ok(result);
        }
        // The watermark must exist before any write: a baseline computed after ingesting a fresh
        // item would sit above every older Eagle edit and hide it forever.
        self.ensure_watermark()?;

        let mut folders_changed = false;
        let mut flat = None;
        if sync_root_meta
            && let Ok(RootSync {
                written,
                flat: parsed,
                smart,
            }) = self.sync_root_meta(&root, true, &mut cache, cancel)
        {
            result.report.folders_synced += written;
            result.report.note_smart_folders(&smart);
            folders_changed = written > 0;
            flat = parsed;
        }

        let mut seen = HashSet::new();
        let mut candidates = Vec::with_capacity(eagle_ids.len());
        {
            let conn = open_read_only(&self.db_path).map_err(|e| e.to_string())?;
            for id in eagle_ids {
                if !is_eagle_id(id) || !seen.insert(id.as_str()) {
                    continue;
                }
                let existing = item_id_for(&conn, id)?.is_some();
                // A hard tombstone (the user deleted it) blocks the import; a re-importable one
                // is judged on what Eagle's metadata says (`write_chunk`).
                if !existing && tombstone_of(&conn, id)? == Some(Tombstone::Hard) {
                    result.report.skipped += 1;
                    continue;
                }
                candidates.push(Candidate {
                    eagle_id: id.clone(),
                    stamp: None,
                    existing,
                });
            }
        }

        let mut outcome = self.ingest(
            &root,
            &candidates,
            flat.as_ref(),
            cancel,
            &mut cache.missing,
        )?;
        cache.apply(&outcome);
        result.report.absorb(outcome.report);
        result.retry = std::mem::take(&mut outcome.retry);
        result.report.cancelled |= outcome.cancelled;
        self.after_write(&outcome, folders_changed, cancel);
        Ok(result)
    }

    // ── Root metadata (folders, tag groups) ─────────────────────────────────────────────

    /// Syncs folders and tag groups from the root `metadata.json`. Returns the number of rows
    /// written plus the flattened root (its tag → group map seeds new tags). Unless `force`,
    /// an unchanged file (same size and mtime as the last pass that synced it) is not read.
    ///
    /// The file is parsed and the stored folders and tag groups are read on a private read-only
    /// connection; only the resulting writes take the shared database lock.
    fn sync_root_meta(
        &self,
        root: &Path,
        force: bool,
        cache: &mut SyncCache,
        cancel: &AtomicBool,
    ) -> Result<RootSync, String> {
        let path = root.join("metadata.json");
        if !path.is_file() {
            return Ok(RootSync::default());
        }
        let sig = FileSig::of(&path);
        if !force && sig.is_some() && cache.root_sig == sig {
            return Ok(RootSync::default());
        }
        let trusted = FileSig::trusted(&path);
        let (parsed, digest) = retry(3, Duration::from_millis(150), || {
            read_root_with_digest(&path).map_err(|e| e.to_string())
        })?;
        let flat = flatten_root_metadata(&parsed);

        let conn = open_read_only(&self.db_path).map_err(|e| e.to_string())?;
        let seen = read_seen_folders(&conn);
        let watermark = read_meta_i64(&conn, META_WATERMARK).unwrap_or(0);
        let stored = load_stored_folders(&conn)?;
        let existing_tag_groups = tag_group_ids_by_name(&conn)?;
        let grouped_tags = load_grouped_tags(&conn)?;
        drop(conn);
        let plan = plan_folders(&stored, &flat, seen.as_ref(), watermark);
        let tag_group_plan = plan_tag_groups(&existing_tag_groups, &grouped_tags, &flat);

        if cancel.load(Ordering::Acquire) {
            return Ok(RootSync::default());
        }
        let now_seen: BTreeSet<String> = flat
            .folders
            .iter()
            .filter_map(|f| f.eagle_id.as_ref().map(|e| e.0.clone()))
            .collect();
        let seen_changed = seen.as_ref() != Some(&now_seen);

        let mut db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.load(Ordering::Acquire) {
            return Ok(RootSync::default());
        }
        let mut written = apply_tag_group_plan(&mut db, tag_group_plan)?;
        written += apply_folder_plan(&mut db, plan, seen_changed.then_some(&now_seen))?;
        // After the folder rows: `folders` rules resolve against them. A failure here must
        // not undo the folder sync, so it is logged and the next re-read retries.
        let smart = match import_smart_folders(db.conn(), &parsed) {
            Ok(import) => import,
            Err(e) => {
                eprintln!("suzaku: Eagle smart folder import failed: {e}");
                SmartFolderImport::default()
            }
        };
        remember_root(db.conn(), digest).map_err(|e| e.to_string())?;
        drop(db);
        for issue in &smart.issues {
            eprintln!("suzaku: Eagle smart folder rule not translated: {issue}");
        }
        cache.root_sig = trusted;
        Ok(RootSync {
            written,
            flat: Some(flat),
            smart,
        })
    }

    // ── Item ingest ─────────────────────────────────────────────────────────────────────

    /// Parses and writes `candidates` in chunks of [`SYNC_CHUNK`].
    fn ingest(
        &self,
        root: &Path,
        candidates: &[Candidate],
        flat: Option<&FlattenedEagleRoot>,
        cancel: &AtomicBool,
        missing: &mut MissingState,
    ) -> Result<ChunkOutcome, String> {
        let mut total = ChunkOutcome::default();
        let mut flat_owned: Option<FlattenedEagleRoot> = None;
        let mut root_synced = flat.is_some();
        for chunk in candidates.chunks(SYNC_CHUNK) {
            if cancel.load(Ordering::Acquire) {
                total.cancelled = true;
                break;
            }
            // Parse on the (possibly slow) Eagle disk without holding any lock.
            let parsed: Vec<Parsed> = chunk
                .par_iter()
                .map(|candidate| {
                    let meta = read_item_metadata(root, &candidate.eagle_id);
                    let dir = if meta.is_none() {
                        probe_info_dir(root, &candidate.eagle_id)
                    } else {
                        DirState::Present
                    };
                    Parsed {
                        candidate,
                        meta,
                        dir,
                    }
                })
                .collect();

            // A brand-new Eagle folder may only exist in a root file the watcher has not
            // re-read yet: refresh the root once so the item lands in it.
            if !root_synced && self.references_unknown_folder(&parsed) {
                let mut scratch = SyncCache::default();
                if let Ok(RootSync {
                    written,
                    flat: parsed_root,
                    smart,
                }) = self.sync_root_meta(root, true, &mut scratch, cancel)
                {
                    total.report.folders_synced += written;
                    total.report.note_smart_folders(&smart);
                    flat_owned = parsed_root;
                    root_synced = true;
                }
            }
            let flat_ref = flat.or(flat_owned.as_ref());

            // Decided here, before the database lock: `images/` must be readable right now
            // (a sleeping or unplugged drive can make this call wait or fail) and the number of
            // vanished items plausible.
            // The burst-wide budget is shared with every other pass (see `MissingGuard`).
            let any_gone = parsed.iter().any(|p| p.dir == DirState::Gone);
            let missing_allowed =
                missing_share_is_plausible(&parsed) && (!any_gone || images_dir_readable(root));
            let budget = if missing_allowed {
                missing.guard.remaining(Instant::now())
            } else {
                0
            };
            let outcome = self.write_chunk(&parsed, flat_ref, budget, cancel)?;
            missing
                .guard
                .consume(outcome.report.trashed, Instant::now());
            // Held back gone items wait with the rest: a later forced pass trashes them within
            // the budget, without relisting `images/`.
            missing.pending.extend(outcome.held_gone.iter().cloned());
            let stop = outcome.cancelled;
            total.absorb(outcome);
            #[cfg(test)]
            AFTER_CHUNK.with(|hook| {
                if let Some(f) = hook.borrow_mut().as_mut() {
                    f();
                }
            });
            if stop {
                break;
            }
        }
        Ok(total)
    }

    fn references_unknown_folder(&self, parsed: &[Parsed]) -> bool {
        let wanted: BTreeSet<&str> = parsed
            .iter()
            .filter_map(|p| p.meta.as_ref())
            .flat_map(|meta| meta.folders.iter().map(String::as_str))
            .collect();
        if wanted.is_empty() {
            return false;
        }
        let Ok(conn) = open_read_only(&self.db_path) else {
            return false;
        };
        wanted
            .into_iter()
            .any(|eagle| folder_id_for(&conn, eagle).ok().flatten().is_none())
    }

    /// Writes one parsed chunk in a single `BEGIN IMMEDIATE` transaction: id allocation, missing
    /// tags, the item rows (with Suzaku-owned state merged back in), Suzaku-only folder
    /// memberships and the edit mask. Only indexed point lookups and writes run under the
    /// database lock; every file was read before it was taken.
    fn write_chunk(
        &self,
        parsed: &[Parsed],
        flat: Option<&FlattenedEagleRoot>,
        missing_budget: usize,
        cancel: &AtomicBool,
    ) -> Result<ChunkOutcome, String> {
        let mut out = ChunkOutcome::default();
        let mut guard = self.db.lock().unwrap_or_else(|e| e.into_inner());
        // Read-Only Mode / a library switch must stop the writes at once.
        if cancel.load(Ordering::Acquire) {
            out.cancelled = true;
            out.report.cancelled = true;
            return Ok(out);
        }
        let tx = guard
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;

        let now = now_ms();
        let mut pending = Vec::with_capacity(parsed.len());
        let mut missing_ids: Vec<&str> = Vec::new();
        for p in parsed {
            let candidate = p.candidate;
            let Some(meta) = &p.meta else {
                if p.dir == DirState::Gone {
                    if candidate.existing && missing_ids.len() < missing_budget {
                        missing_ids.push(candidate.eagle_id.as_str());
                    } else {
                        // Nothing there to ingest, and nothing to retry (an existing item the
                        // budget or the plausibility check held back is found again by the
                        // next forced pass).
                        out.report.skipped += 1;
                        out.unsettled |= !candidate.existing;
                        if candidate.existing {
                            out.held_gone.push(candidate.eagle_id.clone());
                        }
                    }
                    continue;
                }
                out.report.skipped += 1;
                out.retry.push(candidate.eagle_id.clone());
                note_failed(&mut out, candidate);
                continue;
            };
            if meta.id != candidate.eagle_id {
                // A copied `.info` dir whose metadata names another item: never let it
                // overwrite that item.
                out.report.skipped += 1;
                continue;
            }
            let fresh = last_modified(meta);
            // The index says the item was saved after the `metadata.json` we just read: Eagle
            // wrote the index first. Retry rather than ingest (and skip past) the old version.
            if let (Some(stamp), Some(fresh)) = (candidate.stamp, fresh)
                && stamp > fresh
                && now.saturating_sub(stamp) < TORN_GRACE_MS
            {
                out.report.skipped += 1;
                out.retry.push(candidate.eagle_id.clone());
                note_failed(&mut out, candidate);
                continue;
            }
            match tx
                .prepare_cached(
                    "SELECT suzaku_edited, trashed_at_ms IS NOT NULL,
                        CASE WHEN json_valid(eagle_extra_json)
                             THEN CAST(json_extract(eagle_extra_json, '$.lastModified') AS INTEGER)
                        END FROM items WHERE eagle_id=?1",
                )
                .and_then(|mut s| {
                    s.query_row([&meta.id], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, bool>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                        ))
                    })
                    .optional()
                })
                .map_err(|e| e.to_string())?
            {
                Some((edited, trashed, last_modified)) => {
                    let trash_differs = edited & EDIT_TRASH == 0 && meta.is_deleted != trashed;
                    if fresh.is_some()
                        && fresh == last_modified
                        && !trash_differs
                        && edited & EDIT_MISSING == 0
                    {
                        continue;
                    }
                }
                None => {
                    match tombstone_of(&tx, &meta.id)? {
                        // Deleted in Suzaku by the user: stays deleted.
                        Some(Tombstone::Hard) => {
                            out.report.skipped += 1;
                            out.tombstoned.push(meta.id.clone());
                            continue;
                        }
                        // Purged trash the user did not create: comes back when Eagle has it
                        // live again, stays purged while it is in Eagle's own trash.
                        Some(Tombstone::Reimportable) if meta.is_deleted => {
                            out.report.skipped += 1;
                            out.soft_tombstoned.push(meta.id.clone());
                            continue;
                        }
                        Some(Tombstone::Reimportable) | None => {}
                    }
                }
            }
            pending.push(meta);
        }

        if !missing_ids.is_empty() {
            for id in &missing_ids {
                if mark_missing_in_tx(&tx, id, now, &mut out)? == MissingOutcome::Trashed {
                    out.report.trashed += 1;
                }
            }
        }

        if pending.is_empty() {
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(out);
        }

        // Tags and folders by name / Eagle id (indexed point lookups).
        let (tag_lookup, new_tags) = ensure_tags(&tx, pending.iter().copied(), flat)?;
        out.report.new_tags += new_tags;
        let mut folder_lookup: HashMap<String, FolderId> = HashMap::new();
        for meta in &pending {
            for eagle in &meta.folders {
                if !folder_lookup.contains_key(eagle)
                    && let Some(id) = folder_id_for(&tx, eagle)?
                {
                    folder_lookup.insert(eagle.clone(), id);
                }
            }
        }

        let mut updated_ids: Vec<ItemId> = Vec::new();
        write_adopted_chunk_in_tx(
            &tx,
            &pending,
            |meta| meta.id.as_str(),
            |meta, id| to_phoenix_item(meta, id, &folder_lookup, &tag_lookup, now),
            |item, previous| {
                if let Some(folders) = previous {
                    out.report.updated += 1;
                    out.folders.extend(folders.iter().copied());
                    updated_ids.push(item.id);
                } else {
                    out.report.added += 1;
                    out.inserted.push(item.eagle_id.0.clone());
                }
                out.folders.extend(item.folders.iter().copied());
                out.touched.push((
                    item.id,
                    item.eagle_id.0.clone(),
                    item.name.clone(),
                    item.ext.clone(),
                ));
            },
        )
        .map_err(|e| e.to_string())?;
        for id in updated_ids {
            let _ = phoenix_db::exif::delete_item_exif(&tx, id);
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// Moves the items in `gone` (Eagle ids whose `images/<id>.info` folder was positively
    /// found missing by [`find_gone`]) to the trash, at most the burst-wide budget per window.
    ///
    /// Only items the sync may trash count and are trashed: Eagle-origin items whose trash state
    /// the user did not edit. Ids that never qualify (uploads, items without `lastModified`,
    /// the user's own trash) are reported in `never_missing` so they are not found again, ids
    /// whose row is gone (purged since the id cache was read) in `no_row`. What the budget
    /// leaves is kept in `missing.pending` and worked through by the next forced passes without
    /// listing `images/` again. The library root must be readable now and still after the
    /// re-check; a library that lost nearly everything at once (90% and more of the items that
    /// could be trashed) is treated as moved or unreadable: nothing is trashed, the ids wait.
    fn trash_missing(
        &self,
        root: &Path,
        gone: &[String],
        population: usize,
        missing: &mut MissingState,
        cancel: &AtomicBool,
    ) -> Result<ChunkOutcome, String> {
        let mut out = ChunkOutcome::default();
        if gone.is_empty() {
            return Ok(out);
        }
        // Whatever exits early (cancel, an error) leaves everything waiting, never dropped.
        missing.pending = gone.to_vec();
        if !images_dir_readable(root) {
            return Ok(out);
        }
        if population > 200 && gone.len().saturating_mul(10) >= population.saturating_mul(9) {
            missing.pending = gone.to_vec();
            out.report.skipped += gone.len();
            if missing.warned != gone.len() {
                missing.warned = gone.len();
                eprintln!(
                    "suzaku: {} of {population} Eagle items look missing at once — not trashing them (library moved or unreadable?)",
                    gone.len()
                );
            }
            return Ok(out);
        }
        let budget = missing.guard.remaining(Instant::now());
        if budget == 0 {
            missing.pending = gone.to_vec();
            out.report.skipped += gone.len();
            return Ok(out);
        }

        // Which of the ids can be trashed at all, found from the front until the budget is
        // covered (read-only connection: no write lock is held while looking).
        let conn = open_read_only(&self.db_path).map_err(|e| e.to_string())?;
        let mut eligible: Vec<&str> = Vec::new();
        let mut examined = 0usize;
        for chunk in gone.chunks(MISSING_ELIGIBILITY_CHUNK) {
            if eligible.len() >= budget {
                break;
            }
            if cancel.load(Ordering::Acquire) {
                out.cancelled = true;
                return Ok(out);
            }
            let verdicts = eligibility_of(&conn, chunk)?;
            for id in chunk {
                match verdicts.get(id.as_str()) {
                    Some(true) => eligible.push(id),
                    Some(false) => out.never_missing.push(id.clone()),
                    None => out.no_row.push(id.clone()),
                }
            }
            examined += chunk.len();
        }
        eligible.truncate(budget);
        // The loop may have taken one chunk past the budget; the part not trashed now waits.
        let waiting_from = if eligible.len() < budget {
            examined
        } else {
            gone.iter()
                .position(|id| id.as_str() == *eligible.last().expect("budget > 0"))
                .map_or(examined, |last| last + 1)
        };
        // A fresh look, outside the lock, at what is about to be trashed: a folder that came
        // back or a drive that went away since the listing must not cost anyone an item.
        let still_gone: Vec<bool> = eligible
            .par_iter()
            .map(|id| probe_info_dir(root, id) == DirState::Gone)
            .collect();
        if !images_dir_readable(root) {
            missing.pending = gone.to_vec();
            return Ok(ChunkOutcome::default());
        }
        let confirmed: Vec<&str> = eligible
            .iter()
            .zip(&still_gone)
            .filter(|(_, gone)| **gone)
            .map(|(id, _)| *id)
            .collect();

        let mut guard = self.db.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.load(Ordering::Acquire) {
            out.cancelled = true;
            return Ok(out);
        }
        let tx = guard
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let now = now_ms();
        for id in confirmed {
            match mark_missing_in_tx(&tx, id, now, &mut out)? {
                MissingOutcome::Trashed => out.report.trashed += 1,
                MissingOutcome::NoRow => out.no_row.push(id.to_string()),
                MissingOutcome::Ignored => out.never_missing.push(id.to_string()),
                MissingOutcome::AlreadyTrashed => {}
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        drop(guard);
        missing.guard.consume(out.report.trashed, Instant::now());
        missing.pending = gone[waiting_from.min(gone.len())..].to_vec();
        let waiting = missing.pending.len();
        if waiting > 0 {
            out.report.skipped += waiting;
            if missing.warned != waiting {
                missing.warned = waiting;
                eprintln!(
                    "suzaku: {waiting} more missing Eagle items wait for the next pass (trash budget used up)"
                );
            }
        }
        Ok(out)
    }

    /// Eagle ids of the items the sync trashed because their folder vanished (partial index
    /// `idx_items_sync_missing`: a lookup of the flagged rows only, never a table scan).
    fn load_flagged_missing(&self) -> HashSet<String> {
        let Ok(conn) = open_read_only(&self.db_path) else {
            return HashSet::new();
        };
        conn.prepare("SELECT eagle_id FROM items WHERE (suzaku_edited & 32) != 0")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()
            })
            .unwrap_or_default()
    }

    /// Cache invalidation after a pass that wrote rows; marks the catalog for a (coalesced)
    /// rebuild and remembers which folders' counts changed.
    fn after_write(&self, outcome: &ChunkOutcome, folders_changed: bool, cancel: &AtomicBool) {
        if outcome.touched.is_empty() && outcome.invalidate.is_empty() && !folders_changed {
            return;
        }
        // A cancelled pass still committed its rows: their caches must not go stale (only the
        // priming of fresh thumbnails, which touches the disk, is skipped).
        let cancelled = cancel.load(Ordering::Acquire);
        if !outcome.touched.is_empty() || !outcome.invalidate.is_empty() {
            let ids: Vec<ItemId> = outcome
                .touched
                .iter()
                .map(|(id, ..)| *id)
                .chain(outcome.invalidate.iter().copied())
                .collect();
            {
                let mut hints = self.path_hints.lock().unwrap_or_else(|e| e.into_inner());
                let mut thumbs = self
                    .resolved_thumbs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for id in &ids {
                    hints.remove(id);
                    thumbs.remove(id);
                }
            }
            // Prime the thumbnail cache (and the persistent `thumb_paths.idx`, whose later lines
            // win at load) so the grid shows the new/renamed files without a probe per cell.
            let fresh: Vec<(ItemId, PathBuf)> = outcome
                .touched
                .par_iter()
                .filter(|_| !cancelled)
                .filter_map(|(id, eagle_id, name, ext)| {
                    self.resolve_thumb_on_disk(eagle_id, name, ext)
                        .map(|path| (*id, path))
                })
                .collect();
            if !fresh.is_empty() {
                if let Some(idx) = &self.thumb_index_path {
                    crate::fast_tile_cache::append_thumb_paths(idx, &fresh);
                }
                let mut thumbs = self
                    .resolved_thumbs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                thumbs.extend(fresh);
            }
            self.invalidate_folder_covers_for_items(&ids);
        }
        if folders_changed {
            self.invalidate_all_folder_covers();
        } else {
            let mut folders = outcome.folders.clone();
            folders.sort_unstable();
            folders.dedup();
            self.invalidate_folder_covers(&folders);
        }
        self.eagle_refresh
            .dirty_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(outcome.folders.iter().copied());
        self.eagle_refresh.mark_dirty();
    }

    /// Starts the `FastCatalog` rebuild the sync writes asked for: now when `force`, else when
    /// the rebuild interval since the last one elapsed (the watcher's tick). Cancelled passes
    /// never rebuild. In tests the rebuild is synchronous.
    pub(crate) fn flush_catalog(&self, force: bool, cancel: &AtomicBool) {
        if cancel.load(Ordering::Acquire) || !self.eagle_refresh.take_due(force) {
            return;
        }
        #[cfg(not(test))]
        {
            if self
                .catalog_building
                .load(std::sync::atomic::Ordering::Acquire)
            {
                // A build is running (it started before these writes): ask again later.
                self.eagle_refresh.restore_dirty();
                return;
            }
            self.spawn_catalog_build();
        }
        #[cfg(test)]
        if let Ok(conn) = open_read_only(&self.db_path)
            && let Ok(cat) = crate::fast_catalog::FastCatalog::build_from_conn(&conn)
        {
            let dv = self.current_data_version();
            *self.catalog.write().unwrap_or_else(|e| e.into_inner()) =
                Some((std::sync::atomic::AtomicI64::new(dv), cat));
        }
    }

    /// `true` while sync writes are waiting for their catalog rebuild.
    #[cfg(test)]
    pub(crate) fn catalog_refresh_pending(&self) -> bool {
        self.eagle_refresh.is_dirty()
    }

    /// Folders whose direct item counts a sync may have changed, with their fresh counts (one
    /// indexed count each on a private read-only connection, run on the calling worker thread:
    /// never the UI's connections). When too many folders changed, or a count query failed, the
    /// counts of *every* folder are recomputed with one grouped query instead. `None` only when
    /// that failed too — and then the dirty set is kept, so the next delivery tries again
    /// instead of leaving the displayed counts stale.
    pub(crate) fn take_eagle_folder_counts(&self) -> Option<Vec<(FolderId, u32)>> {
        const MAX_FOLDERS: usize = 20_000;
        let folders: BTreeSet<FolderId> = self
            .eagle_refresh
            .dirty_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if folders.is_empty() {
            return Some(Vec::new());
        }
        let conn = open_read_only(&self.db_path).ok()?;
        let counts = if folders.len() > MAX_FOLDERS {
            None
        } else {
            direct_counts(&conn, &folders)
        }
        .or_else(|| all_direct_counts(&conn))?;
        // Only what was computed is cleared; a folder marked meanwhile stays dirty.
        let mut dirty = self
            .eagle_refresh
            .dirty_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for folder in &folders {
            dirty.remove(folder);
        }
        Some(counts)
    }

    // ── Delta bookkeeping ───────────────────────────────────────────────────────────────

    /// Every `items.eagle_id`, the hard-tombstoned ids and the ids that never came from Eagle
    /// (no stored Eagle JSON), in sequential reads on a private read-only connection (never
    /// blocks the UI's connections). Loaded once per library object, then kept current by the
    /// passes themselves ([`SyncCache`]).
    fn load_known_eagle_ids(&self) -> Result<(IdSet, IdSet, IdSet), String> {
        let conn = open_read_only(&self.db_path).map_err(|e| e.to_string())?;
        let mut known: HashSet<Box<str>> = HashSet::new();
        let mut local_only: HashSet<Box<str>> = HashSet::new();
        {
            // "Never missing": no stored Eagle JSON / no `lastModified` in it (a cheap text test
            // here; the exact check runs when an id is about to be trashed), or the user's own
            // trash state.
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT eagle_id,
                            eagle_extra_json IS NULL
                            OR instr(eagle_extra_json, '\"lastModified\"') = 0
                            OR (suzaku_edited & {EDIT_TRASH}) != 0
                     FROM items"
                ))
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (id, local) = row.map_err(|e| e.to_string())?;
                let id = id.into_boxed_str();
                if local {
                    local_only.insert(id.clone());
                }
                known.insert(id);
            }
        }
        let mut tombstones = HashSet::new();
        {
            let mut stmt = conn
                .prepare("SELECT eagle_id FROM deleted_items WHERE reimportable = 0")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for row in rows {
                let id = row.map_err(|e| e.to_string())?;
                if !known.contains(id.as_str()) {
                    tombstones.insert(id.into_boxed_str());
                }
            }
        }
        Ok((known, tombstones, local_only))
    }

    /// The current watermark, creating it on the first pass from the newest `lastModified`
    /// already in the database (adoption stores Eagle's full item JSON, including
    /// `lastModified`, in `eagle_extra_json`). One-time cost.
    fn ensure_watermark(&self) -> Result<i64, String> {
        self.ensure_watermark_and_sigs(false).map(|(w, _)| w)
    }

    /// Reads the watermark (creating it if missing) and, when `load_sigs` is set, the last
    /// persisted file signatures from `schema_meta` on the same read-only connection.
    fn ensure_watermark_and_sigs(
        &self,
        load_sigs: bool,
    ) -> Result<(i64, Option<PersistedSigs>), String> {
        let conn = open_read_only(&self.db_path).map_err(|e| e.to_string())?;
        let sigs = load_sigs.then(|| read_persisted_sigs(&conn));
        if let Some(value) = read_meta_i64(&conn, META_WATERMARK) {
            return Ok((value, sigs));
        }
        let from_extra: Option<i64> = conn
            .query_row(
                "SELECT MAX(CAST(json_extract(eagle_extra_json, '$.lastModified') AS INTEGER))
                 FROM items
                 WHERE eagle_extra_json IS NOT NULL AND json_valid(eagle_extra_json)",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let baseline = match from_extra {
            Some(v) => v,
            None => conn
                .query_row("SELECT MAX(modified_at_ms) FROM items", [], |r| {
                    r.get::<_, Option<i64>>(0)
                })
                .map_err(|e| e.to_string())?
                .unwrap_or(0),
        };
        drop(conn);
        self.write_watermark(baseline)?;
        Ok((baseline, sigs))
    }

    /// Persists any changed file signatures in `cache` to `schema_meta` (no-op when unchanged).
    fn persist_sync_sigs(&self, cache: &mut SyncCache) -> Result<(), String> {
        let desired = PersistedSigs {
            root: cache.root_sig,
            mtime: cache.mtime_sig,
            images: cache.images_sig,
        };
        if desired != cache.persisted {
            self.write_sync_bookkeeping(None, Some(desired))?;
            cache.persisted = desired;
        }
        Ok(())
    }

    /// Stores the watermark in `schema_meta`. The write bumps SQLite's `data_version`; a
    /// catalog that was fresh before it is restamped so a bookkeeping-only write never throws
    /// the warm `FastCatalog` away. The catalog's version is read inside the write transaction
    /// (nothing else can commit while it is held) and again after the commit; that the commit
    /// was ours alone is proven by the writer connection's own `data_version`, which only moves
    /// for other connections' commits ([`LiveLibrary::writer_saw_foreign_commit`]).
    fn write_watermark(&self, value: i64) -> Result<(), String> {
        self.write_sync_bookkeeping(Some(value), None)
    }

    /// Writes Eagle sync bookkeeping (`eagle_sync_watermark` and/or persisted `FileSig` keys) in
    /// one transaction and restamps a fresh `FastCatalog` if no foreign commit intervened.
    fn write_sync_bookkeeping(
        &self,
        watermark: Option<i64>,
        sigs: Option<PersistedSigs>,
    ) -> Result<(), String> {
        let mut db = self.lock_writer_ready().map_err(|e| e.to_string())?;
        let (tx, stamp) = self.begin_write(db.conn_mut()).map_err(|e| e.to_string())?;
        if let Some(value) = watermark {
            tx.execute(
                "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![META_WATERMARK, value.to_string()],
            )
            .map_err(|e| e.to_string())?;
        }
        if let Some(sigs) = sigs {
            for (key, sig) in [
                (META_ROOT_SIG, sigs.root),
                (META_MTIME_SIG, sigs.mtime),
                (META_IMAGES_SIG, sigs.images),
            ] {
                if let Some(encoded) = sig.and_then(|s| s.encode()) {
                    tx.execute(
                        "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        params![key, encoded],
                    )
                    .map_err(|e| e.to_string())?;
                } else {
                    tx.execute("DELETE FROM schema_meta WHERE key = ?1", [key])
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        let _in_flight = self.begin_bookkeeping_commit();
        tx.commit().map_err(|e| e.to_string())?;
        #[cfg(test)]
        AFTER_OWN_COMMIT.with(|hook| {
            if let Some(f) = hook.borrow_mut().as_mut() {
                f();
            }
        });
        // Order matters: the catalog's version first, the foreign-commit checks second. A commit
        // that lands before the first read is also visible to the second.
        let post = self.current_data_version();
        if let Some(post) = self.seal_commit(&db, stamp, post) {
            self.restamp_catalog_own_commit(stamp.pre_dv, post);
        }
        drop(_in_flight);
        Ok(())
    }
}

/// Direct (non-trashed) item counts of `folders`, one indexed count each.
fn direct_counts(
    conn: &rusqlite::Connection,
    folders: &BTreeSet<FolderId>,
) -> Option<Vec<(FolderId, u32)>> {
    let mut stmt = conn
        .prepare(
            "SELECT COUNT(*) FROM item_folders ifo JOIN items i ON i.id = ifo.item_id
             WHERE ifo.folder_id = ?1 AND i.trashed_at_ms IS NULL",
        )
        .ok()?;
    let mut counts = Vec::with_capacity(folders.len());
    for folder in folders {
        counts.push((*folder, stmt.query_row([folder.0], |r| r.get(0)).ok()?));
    }
    Some(counts)
}

/// Direct (non-trashed) item counts of every folder, in one grouped query.
fn all_direct_counts(conn: &rusqlite::Connection) -> Option<Vec<(FolderId, u32)>> {
    let mut stmt = conn
        .prepare(
            "SELECT f.id, COALESCE(c.n, 0) FROM folders f
             LEFT JOIN (SELECT ifo.folder_id AS folder_id, COUNT(*) AS n
                        FROM item_folders ifo JOIN items i ON i.id = ifo.item_id
                        WHERE i.trashed_at_ms IS NULL GROUP BY ifo.folder_id) c
                    ON c.folder_id = f.id",
        )
        .ok()?;
    let rows = stmt
        .query_map([], |r| Ok((FolderId(r.get(0)?), r.get::<_, u32>(1)?)))
        .ok()?;
    rows.collect::<Result<Vec<_>, _>>().ok()
}

/// What reading the root `metadata.json` gave.
#[derive(Default)]
struct RootSync {
    written: usize,
    flat: Option<FlattenedEagleRoot>,
    smart: SmartFolderImport,
}

impl EagleSyncReport {
    fn note_smart_folders(&mut self, import: &SmartFolderImport) {
        self.smart_folders += import.added + import.updated;
        self.smart_folder_issues += import.issues.len();
    }
}

fn is_cancelled(cancel: &AtomicBool, report: &mut EagleSyncReport) -> bool {
    let cancelled = cancel.load(Ordering::Acquire);
    report.cancelled |= cancelled;
    cancelled
}

/// Records a failed ingest of `candidate` (caps the watermark for an existing item).
fn note_failed(out: &mut ChunkOutcome, candidate: &Candidate) {
    if candidate.existing
        && let Some(stamp) = candidate.stamp
    {
        out.min_failed_stamp = Some(out.min_failed_stamp.map_or(stamp, |m: i64| m.min(stamp)));
    }
}

/// `false` when a large share of a chunk's items are all gone at once: that looks like an
/// unreadable library, not Eagle emptying its trash.
fn missing_share_is_plausible(parsed: &[Parsed]) -> bool {
    let gone = parsed
        .iter()
        .filter(|p| p.meta.is_none() && p.dir == DirState::Gone)
        .count();
    !(gone > 20 && gone * 4 > parsed.len())
}

/// The library's `images/` folder can be opened right now.
fn images_dir_readable(root: &Path) -> bool {
    std::fs::read_dir(root.join("images")).is_ok()
}

fn probe_info_dir(root: &Path, eagle_id: &str) -> DirState {
    if !is_eagle_id(eagle_id) {
        return DirState::Unknown;
    }
    match std::fs::metadata(root.join("images").join(format!("{eagle_id}.info"))) {
        Ok(_) => DirState::Present,
        Err(e) => classify_probe_error(e.kind(), e.raw_os_error()),
    }
}

/// Reads the answer of a failed `stat` of `images/<id>.info`. Only "the name is not in an
/// existing directory" (`ENOENT` / Windows `ERROR_FILE_NOT_FOUND`, both 2) means gone. Windows
/// maps a missing path component, drive or network share (`ERROR_PATH_NOT_FOUND` 3,
/// `ERROR_INVALID_DRIVE` 15, `ERROR_BAD_NETPATH` 53, ...) to the very same `ErrorKind::NotFound`,
/// and those are what an unplugged or remounting drive produces: they are unknown, never gone.
fn classify_probe_error(kind: std::io::ErrorKind, raw_os_error: Option<i32>) -> DirState {
    const FILE_NOT_FOUND: i32 = 2;
    if kind == std::io::ErrorKind::NotFound && raw_os_error == Some(FILE_NOT_FOUND) {
        DirState::Gone
    } else {
        DirState::Unknown
    }
}

/// Ids per query when the missing-item check asks the database which of them can be trashed.
const MISSING_ELIGIBILITY_CHUNK: usize = 500;

/// For each id in `ids` that has a row: whether the sync may trash it as missing (an Eagle-origin
/// item whose trash state the user did not edit). Ids without a row are absent from the map.
fn eligibility_of<'a>(
    conn: &rusqlite::Connection,
    ids: &'a [String],
) -> Result<HashMap<&'a str, bool>, String> {
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT eagle_id, ({} AND (suzaku_edited & {EDIT_TRASH}) = 0)
         FROM items WHERE eagle_id IN ({placeholders})",
        phoenix_db::items::EAGLE_ORIGIN_SQL
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(ids.iter()), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })
        .map_err(|e| e.to_string())?;
    let mut by_id: HashMap<String, bool> = HashMap::with_capacity(ids.len());
    for row in rows {
        let (id, ok) = row.map_err(|e| e.to_string())?;
        by_id.insert(id, ok);
    }
    Ok(ids
        .iter()
        .filter_map(|id| by_id.get(id).map(|ok| (id.as_str(), *ok)))
        .collect())
}

/// How many entries of the `images/` listing pass between two looks at the cancel flag.
const LISTING_CANCEL_EVERY: usize = 4096;

/// What one look at `images/` found.
#[derive(Default)]
struct GoneScan {
    /// Known Eagle-origin items whose `images/<id>.info` folder is positively gone.
    gone: Vec<String>,
    /// Items flagged missing earlier whose folder is back.
    restored: Vec<String>,
    /// `true` only when `images/` was actually verified (or already known clean at the same sig)
    /// without failing, aborting midway, or deferring due to `busy_wait`.
    verified: bool,
}

/// Looks at `images/` once and answers both questions: which known Eagle-origin items have no
/// folder any more, and which items flagged missing (`flagged`) have one again.
///
/// Absence is established by listing `images/` once (cancellable) and then confirming each
/// leftover with a `stat` that must answer "not found" ([`classify_probe_error`]) — never by an
/// id missing from `mtime.json`, which leaves out hundreds of thousands of items that are on
/// disk. Flagged items are answered by the same listing, without a `stat` each. The listing is
/// skipped while the directory's signature is unchanged since the last one (and nothing was left
/// undone), and while the directory is busy (never settles) it is repeated at most every
/// [`BUSY_RELIST_AFTER`]. Called for forced passes and the fallback scan only.
#[allow(clippy::too_many_arguments)]
fn find_gone(
    root: &Path,
    known: &HashSet<Box<str>>,
    local_only: &HashSet<Box<str>>,
    flagged: &HashSet<String>,
    presence: &Presence,
    missing: &mut MissingState,
    cancel: &AtomicBool,
    force: bool,
) -> GoneScan {
    let images = root.join("images");
    let mut scan = GoneScan::default();
    let mut carried: HashSet<String> = HashSet::new();
    let mut did_list = false;
    let mut listed_trusted = None;
    let mut leftover: Vec<String> = match presence {
        Presence::Unlisted(absent) => {
            missing.pending.clear();
            // The fallback scan listed `images/` itself: a flagged item that is not among the
            // absent ones has its folder.
            let absent_set: HashSet<&str> = absent.iter().map(String::as_str).collect();
            scan.restored = flagged
                .iter()
                .filter(|id| !absent_set.contains(id.as_str()))
                .cloned()
                .collect();
            absent.clone()
        }
        Presence::Listed(listed) => {
            let sig = FileSig::of(&images);
            let trusted = FileSig::trusted(&images);
            let age = missing.listed_at.map(|t| t.elapsed());
            let relist_due = age.is_none_or(|t| t >= IMAGES_RELIST_AFTER);
            let unchanged = sig.is_some() && missing.images_sig == sig;
            // Actively written to: not worth listing again right away.
            let busy_wait = trusted.is_none()
                && age.is_some_and(|t| t < missing.busy_relist_after.unwrap_or(BUSY_RELIST_AFTER));
            if !force || (unchanged && !relist_due) || busy_wait {
                if force {
                    // Nothing new can be gone: what an earlier pass found and could not trash
                    // yet (budget) is simply worked through, no relisting, no stat per id.
                    scan.gone = std::mem::take(&mut missing.pending);
                    scan.verified = unchanged && !relist_due && !busy_wait;
                }
                return scan;
            }
            let mut pending: HashSet<&str> = known
                .iter()
                .map(|id| &**id)
                // Items already flagged missing are answered by the listing (restored or
                // still gone), never probed or trashed again.
                .filter(|id| {
                    !listed.contains(id) && !local_only.contains(*id) && !flagged.contains(*id)
                })
                .collect();
            if !pending.is_empty() || !flagged.is_empty() {
                let Ok(entries) = std::fs::read_dir(&images) else {
                    return scan;
                };
                for (n, entry) in entries.enumerate() {
                    if n % LISTING_CANCEL_EVERY == 0 && cancel.load(Ordering::Acquire) {
                        return GoneScan::default();
                    }
                    let Ok(entry) = entry else {
                        // A listing that failed midway proves nothing about what is absent.
                        return GoneScan::default();
                    };
                    let name = entry.file_name();
                    if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".info")) {
                        pending.remove(id);
                        if flagged.contains(id) {
                            scan.restored.push(id.to_string());
                        }
                    }
                }
                missing.stats.listings += 1;
                // The listing answers afresh what is gone; ids that were already confirmed
                // gone are not stat-ed again (`trash_missing` looks again at what it trashes).
                carried = missing.pending.iter().cloned().collect();
                did_list = true;
                listed_trusted = trusted;
            }
            pending.into_iter().map(str::to_string).collect()
        }
    };
    if cancel.load(Ordering::Acquire) {
        return GoneScan::default();
    }
    if leftover.is_empty() {
        if !images_dir_readable(root) {
            return GoneScan::default();
        }
        if did_list {
            missing.pending.clear();
            // Only a listing that really ran and succeeded is remembered: a pass with nothing to
            // look for must not make the next one skip a listing it needs.
            missing.images_sig = listed_trusted;
            missing.listed_at = Some(Instant::now());
        }
        scan.verified = true;
        return scan;
    }
    let to_probe = leftover.iter().filter(|id| !carried.contains(*id)).count();
    missing.stats.probes += to_probe;
    let confirmed: Vec<bool> = leftover
        .par_iter()
        .map(|id| carried.contains(id) || probe_info_dir(root, id) == DirState::Gone)
        .collect();
    // The library must still be readable after probing (a drive that vanished mid-way would
    // have made every probe fail).
    if !images_dir_readable(root) {
        return GoneScan::default();
    }
    if did_list {
        missing.pending.clear();
        missing.images_sig = listed_trusted;
        missing.listed_at = Some(Instant::now());
    }
    let mut keep = confirmed.into_iter();
    leftover.retain(|_| keep.next().unwrap_or(false));
    scan.gone = leftover;
    scan.verified = true;
    scan
}

/// What [`mark_missing_in_tx`] did with one id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissingOutcome {
    /// Newly moved to the trash.
    Trashed,
    /// Already in the trash (flagged as missing now); nothing was rewritten.
    AlreadyTrashed,
    /// Not Eagle's to trash: a Suzaku upload, an item without `lastModified`, or the user
    /// changed its trash state.
    Ignored,
    /// No row with that Eagle id.
    NoRow,
}

/// Trashes the item with `eagle_id` because its Eagle folder is gone, inside the caller's
/// transaction. Only items that came from Eagle (stored Eagle JSON) and whose trash state the
/// user has not changed. An item already in the trash keeps its timestamp.
fn mark_missing_in_tx(
    tx: &rusqlite::Transaction<'_>,
    eagle_id: &str,
    now: i64,
    out: &mut ChunkOutcome,
) -> Result<MissingOutcome, String> {
    let row: Option<(u32, Option<i64>, i64, bool)> = tx
        .query_row(
            &format!(
                "SELECT id, trashed_at_ms, suzaku_edited, {}
                 FROM items WHERE eagle_id = ?1",
                phoenix_db::items::EAGLE_ORIGIN_SQL
            ),
            [eagle_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((id, trashed_at, mask, from_eagle)) = row else {
        return Ok(MissingOutcome::NoRow);
    };
    if !from_eagle || mask & EDIT_TRASH != 0 {
        return Ok(MissingOutcome::Ignored);
    }
    if trashed_at.is_some() && mask & EDIT_MISSING != 0 {
        return Ok(MissingOutcome::AlreadyTrashed);
    }
    let newly = trashed_at.is_none();
    if newly {
        tx.execute(
            "UPDATE items SET trashed_at_ms = ?2 WHERE id = ?1",
            params![id, now],
        )
        .map_err(|e| e.to_string())?;
    }
    // The trash UPDATE fired the edit trigger: restore the mask, with only the missing flag
    // added to what the user had set.
    tx.execute(
        "UPDATE items SET suzaku_edited = ?2 WHERE id = ?1",
        params![id, (mask & EDIT_USER_BITS) | EDIT_MISSING],
    )
    .map_err(|e| e.to_string())?;
    let mut stmt = tx
        .prepare_cached("SELECT folder_id FROM item_folders WHERE item_id = ?1")
        .map_err(|e| e.to_string())?;
    let folders = stmt
        .query_map([id], |r| r.get::<_, u32>(0))
        .map_err(|e| e.to_string())?;
    for folder in folders {
        out.folders
            .push(FolderId(folder.map_err(|e| e.to_string())?));
    }
    out.invalidate.push(ItemId(id));
    Ok(if newly {
        MissingOutcome::Trashed
    } else {
        MissingOutcome::AlreadyTrashed
    })
}

// ── Lookups ─────────────────────────────────────────────────────────────────────────────

fn item_id_for(conn: &rusqlite::Connection, eagle_id: &str) -> Result<Option<ItemId>, String> {
    conn.prepare_cached("SELECT id FROM items WHERE eagle_id = ?1")
        .and_then(|mut s| s.query_row([eagle_id], |r| r.get::<_, u32>(0)).optional())
        .map(|id| id.map(ItemId))
        .map_err(|e| e.to_string())
}

/// A tombstone left by a hard delete (see migration 0008).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tombstone {
    /// The user deleted the item (or a live one was deleted): never imported again.
    Hard,
    /// Trash the user did not create was purged: imported again when Eagle has it live.
    Reimportable,
}

fn tombstone_of(conn: &rusqlite::Connection, eagle_id: &str) -> Result<Option<Tombstone>, String> {
    let flag: Option<i64> = conn
        .prepare_cached("SELECT reimportable FROM deleted_items WHERE eagle_id = ?1")
        .and_then(|mut s| s.query_row([eagle_id], |r| r.get(0)).optional())
        .map_err(|e| e.to_string())?;
    Ok(flag.map(|f| {
        if f != 0 {
            Tombstone::Reimportable
        } else {
            Tombstone::Hard
        }
    }))
}

fn folder_id_for(conn: &rusqlite::Connection, eagle_id: &str) -> Result<Option<FolderId>, String> {
    conn.prepare_cached("SELECT id FROM folders WHERE eagle_id = ?1")
        .and_then(|mut s| s.query_row([eagle_id], |r| r.get::<_, u32>(0)).optional())
        .map(|id| id.map(FolderId))
        .map_err(|e| e.to_string())
}

fn read_meta_i64(conn: &rusqlite::Connection, key: &str) -> Option<i64> {
    conn.query_row("SELECT value FROM schema_meta WHERE key = ?1", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .ok()
    .flatten()
    .and_then(|v| v.trim().parse().ok())
}

fn read_meta_sig(conn: &rusqlite::Connection, key: &str) -> Option<FileSig> {
    conn.query_row("SELECT value FROM schema_meta WHERE key = ?1", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .ok()
    .flatten()
    .and_then(|v| FileSig::decode(&v))
}

fn read_persisted_sigs(conn: &rusqlite::Connection) -> PersistedSigs {
    PersistedSigs {
        root: read_meta_sig(conn, META_ROOT_SIG),
        mtime: read_meta_sig(conn, META_MTIME_SIG),
        images: read_meta_sig(conn, META_IMAGES_SIG),
    }
}

/// Every Eagle folder id a previous pass saw in the root `metadata.json`. An Eagle folder
/// missing from `folders` but listed here was deleted in Suzaku and is not re-created.
fn read_seen_folders(conn: &rusqlite::Connection) -> Option<BTreeSet<String>> {
    let raw: String = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key = ?1",
            [META_SEEN_FOLDERS],
            |r| r.get(0),
        )
        .optional()
        .ok()??;
    Some(
        raw.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect(),
    )
}

/// Ids for every tag the chunk names, inserting missing tags (grouped per the root metadata
/// when known) inside the caller's transaction. Existing tags keep their group. Also returns
/// how many tags were created.
fn ensure_tags<'a>(
    conn: &rusqlite::Connection,
    metas: impl Iterator<Item = &'a EagleItemMetadata>,
    flat: Option<&FlattenedEagleRoot>,
) -> Result<(HashMap<String, TagId>, usize), String> {
    let names: BTreeSet<&str> = metas
        .flat_map(|m| m.tags.iter().map(String::as_str))
        .collect();
    let mut lookup = HashMap::with_capacity(names.len());
    if names.is_empty() {
        return Ok((lookup, 0));
    }
    let group_ids: HashMap<String, u32> = match flat {
        Some(_) => tag_group_ids_by_name(conn)?,
        None => HashMap::new(),
    };
    let mut created = 0;
    for name in names {
        let existing: Option<u32> = conn
            .prepare_cached("SELECT id FROM tags WHERE name = ?1")
            .and_then(|mut s| s.query_row([name], |r| r.get(0)).optional())
            .map_err(|e| e.to_string())?;
        let id = match existing {
            Some(id) => id,
            None => {
                let group = flat
                    .and_then(|f| f.tag_to_group.get(name))
                    .and_then(|gid| f_group_name(flat, *gid))
                    .and_then(|group_name| group_ids.get(group_name).copied());
                created += 1;
                conn.query_row(
                    "INSERT INTO tags (name, group_id) VALUES (?1, ?2) RETURNING id",
                    params![name, group],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?
            }
        };
        lookup.insert(name.to_string(), TagId(id));
    }
    Ok((lookup, created))
}

/// Name of a flattened (dense, 1-based) tag group id.
fn f_group_name(flat: Option<&FlattenedEagleRoot>, id: phoenix_core::TagGroupId) -> Option<&str> {
    let flat = flat?;
    flat.tag_groups
        .get((id.0 as usize).checked_sub(1)?)
        .map(|g| g.name.as_str())
}

fn tag_group_ids_by_name(conn: &rusqlite::Connection) -> Result<HashMap<String, u32>, String> {
    let mut stmt = conn
        .prepare("SELECT name, id FROM tag_groups")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

fn load_grouped_tags(conn: &rusqlite::Connection) -> Result<HashSet<String>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM tags WHERE group_id IS NOT NULL")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

// ── Root metadata writers ───────────────────────────────────────────────────────────────

struct NewTagGroup {
    name: String,
    color_hex: String,
}

#[derive(Clone, Copy)]
enum PlannedGroupRef {
    Existing(u32),
    New(usize),
}

struct TagGroupSyncPlan {
    new_groups: Vec<NewTagGroup>,
    tag_assignments: Vec<(String, PlannedGroupRef)>,
}

impl TagGroupSyncPlan {
    fn is_empty(&self) -> bool {
        self.new_groups.is_empty() && self.tag_assignments.is_empty()
    }
}

/// Plans new tag groups Eagle added and tags newly placed in a group, computed off-lock from a
/// read-only snapshot. Existing Suzaku tag groups keep their colour and collapsed flag, and tags
/// Suzaku already grouped keep their group.
fn plan_tag_groups(
    existing_groups: &HashMap<String, u32>,
    grouped_tags: &HashSet<String>,
    flat: &FlattenedEagleRoot,
) -> TagGroupSyncPlan {
    let mut new_groups: Vec<NewTagGroup> = Vec::new();
    let mut new_group_idx: HashMap<&str, usize> = HashMap::new();
    for group in &flat.tag_groups {
        if !existing_groups.contains_key(&group.name)
            && !new_group_idx.contains_key(group.name.as_str())
        {
            let idx = new_groups.len();
            new_group_idx.insert(group.name.as_str(), idx);
            new_groups.push(NewTagGroup {
                name: group.name.clone(),
                color_hex: group.color_hex.clone(),
            });
        }
    }

    let mut tag_assignments: Vec<(String, PlannedGroupRef)> = Vec::new();
    for (tag, flat_gid) in &flat.tag_to_group {
        if grouped_tags.contains(tag) {
            continue;
        }
        let Some(group_name) = f_group_name(Some(flat), *flat_gid) else {
            continue;
        };
        let target = if let Some(&id) = existing_groups.get(group_name) {
            PlannedGroupRef::Existing(id)
        } else if let Some(&idx) = new_group_idx.get(group_name) {
            PlannedGroupRef::New(idx)
        } else {
            continue;
        };
        tag_assignments.push((tag.clone(), target));
    }

    TagGroupSyncPlan {
        new_groups,
        tag_assignments,
    }
}

/// Applies a [`TagGroupSyncPlan`] in one `BEGIN IMMEDIATE` transaction with prepared statements.
/// Performs zero SQLite work when the plan is empty.
fn apply_tag_group_plan(db: &mut PhoenixDb, plan: TagGroupSyncPlan) -> Result<usize, String> {
    if plan.is_empty() {
        return Ok(0);
    }

    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let mut written = 0;

    let mut new_group_ids: Vec<u32> = Vec::with_capacity(plan.new_groups.len());
    if !plan.new_groups.is_empty() {
        let mut insert_group = tx
            .prepare(
                "INSERT INTO tag_groups (name, color_hex, collapsed_by_default)
                 VALUES (?1, ?2, 0)
                 ON CONFLICT(name) DO NOTHING
                 RETURNING id",
            )
            .map_err(|e| e.to_string())?;
        let mut select_group_id = tx
            .prepare("SELECT id FROM tag_groups WHERE name = ?1")
            .map_err(|e| e.to_string())?;

        for group in &plan.new_groups {
            let inserted_id: Option<u32> = insert_group
                .query_row(params![group.name, group.color_hex], |r| r.get(0))
                .optional()
                .map_err(|e| e.to_string())?;
            let id = match inserted_id {
                Some(id) => {
                    written += 1;
                    id
                }
                None => select_group_id
                    .query_row([group.name.as_str()], |r| r.get(0))
                    .map_err(|e| e.to_string())?,
            };
            new_group_ids.push(id);
        }
    }

    if !plan.tag_assignments.is_empty() {
        let mut upsert_tag = tx
            .prepare(
                "INSERT INTO tags (name, group_id) VALUES (?1, ?2)
                 ON CONFLICT(name) DO UPDATE SET group_id = excluded.group_id
                 WHERE tags.group_id IS NULL",
            )
            .map_err(|e| e.to_string())?;

        for (tag, target) in &plan.tag_assignments {
            let group_id = match *target {
                PlannedGroupRef::Existing(id) => id,
                PlannedGroupRef::New(idx) => new_group_ids[idx],
            };
            let changed = upsert_tag
                .execute(params![tag, group_id])
                .map_err(|e| e.to_string())?;
            written += changed;
        }
    }

    tx.commit().map_err(|e| e.to_string())?;
    Ok(written)
}

/// One stored folder row, as far as the sync needs it.
struct StoredFolder {
    id: FolderId,
    description: Option<String>,
    modified_at_ms: i64,
    cover_item_id: Option<ItemId>,
    pinned: bool,
}

fn load_stored_folders(
    conn: &rusqlite::Connection,
) -> Result<HashMap<String, StoredFolder>, String> {
    let mut stored: HashMap<String, StoredFolder> = HashMap::new();
    let mut stmt = conn
        .prepare(
            "SELECT id, eagle_id, description, modified_at_ms, cover_item_id, pinned
             FROM folders WHERE eagle_id IS NOT NULL",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    while let Some(r) = rows.next().map_err(|e| e.to_string())? {
        let id: u32 = r.get(0).map_err(|e| e.to_string())?;
        let Some(eagle) = r.get::<_, Option<String>>(1).map_err(|e| e.to_string())? else {
            continue;
        };
        stored.insert(
            eagle,
            StoredFolder {
                id: FolderId(id),
                description: r.get(2).map_err(|e| e.to_string())?,
                modified_at_ms: r.get(3).map_err(|e| e.to_string())?,
                cover_item_id: r
                    .get::<_, Option<u32>>(4)
                    .map_err(|e| e.to_string())?
                    .map(ItemId),
                pinned: r.get::<_, i64>(5).map_err(|e| e.to_string())? != 0,
            },
        );
    }
    Ok(stored)
}

/// Ids at or above this are placeholders for folders the plan creates; the real ids are
/// allocated inside the write transaction ([`apply_folder_plan`]).
const NEW_FOLDER_ID_BASE: u32 = 0x8000_0000;

/// Maps the flattened Eagle tree onto stored rows by `eagle_id`, and plans only rows that are
/// new or that Eagle changed after the local row (`modificationTime` > `modified_at_ms`;
/// Suzaku stamps its own edits with now). Pinned state, cover and a non-empty local description
/// are always kept. New folders carry placeholder ids (`>= NEW_FOLDER_ID_BASE`).
///
/// An Eagle folder that has no row is only created when it is new to Suzaku: absent from
/// `seen` (ids earlier passes saw), or — before any pass recorded `seen` — modified after the
/// item watermark (so folders the user deleted locally since adoption stay deleted).
///
/// A move or rename in Eagle applies only when Eagle bumps that folder's `modificationTime`;
/// sibling `sort_order` of untouched folders is not re-derived.
fn plan_folders(
    stored: &HashMap<String, StoredFolder>,
    flat: &FlattenedEagleRoot,
    seen: Option<&BTreeSet<String>>,
    watermark: i64,
) -> Vec<Folder> {
    let mut next_new = NEW_FOLDER_ID_BASE;
    let mut flat_to_real: HashMap<FolderId, FolderId> = HashMap::with_capacity(flat.folders.len());
    let mut rows: Vec<Folder> = Vec::new();
    for folder in &flat.folders {
        let Some(eagle) = folder.eagle_id.as_ref() else {
            continue;
        };
        let parent = folder.parent_id.and_then(|p| flat_to_real.get(&p).copied());
        match stored.get(&eagle.0) {
            Some(local) => {
                flat_to_real.insert(folder.id, local.id);
                if folder.modified_at_ms <= local.modified_at_ms {
                    continue;
                }
                let description = match &local.description {
                    Some(d) if !d.trim().is_empty() => Some(d.clone()),
                    _ => folder.description.clone(),
                };
                rows.push(Folder {
                    id: local.id,
                    parent_id: parent,
                    description,
                    cover_item_id: local.cover_item_id,
                    pinned: local.pinned,
                    ..folder.clone()
                });
            }
            None => {
                let is_new = match seen {
                    Some(seen) => !seen.contains(&eagle.0),
                    None => folder.modified_at_ms > watermark,
                };
                if !is_new {
                    // Deleted in Suzaku: its children attach to the nearest kept ancestor
                    // (or the root) instead.
                    if let Some(p) = parent {
                        flat_to_real.insert(folder.id, p);
                    }
                    continue;
                }
                let id = FolderId(next_new);
                next_new += 1;
                flat_to_real.insert(folder.id, id);
                rows.push(Folder {
                    id,
                    eagle_id: Some(EagleId(eagle.0.clone())),
                    parent_id: parent,
                    ..folder.clone()
                });
            }
        }
    }
    rows
}

/// Writes a [`plan_folders`] plan in one `BEGIN IMMEDIATE` transaction, allocating the new
/// folders' ids above `MAX(id)` after the write lock is held, and records the Eagle folder ids
/// seen (`seen_update`) in the same transaction. Returns the rows written.
fn apply_folder_plan(
    db: &mut PhoenixDb,
    mut rows: Vec<Folder>,
    seen_update: Option<&BTreeSet<String>>,
) -> Result<usize, String> {
    if rows.is_empty() && seen_update.is_none() {
        return Ok(0);
    }
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let max_id: u32 = tx
        .query_row("SELECT COALESCE(MAX(id), 0) FROM folders", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let remap = |id: FolderId| -> Result<FolderId, String> {
        if id.0 >= NEW_FOLDER_ID_BASE {
            max_id
                .checked_add(1 + (id.0 - NEW_FOLDER_ID_BASE))
                .map(FolderId)
                .ok_or_else(|| "folder id space exhausted".to_string())
        } else {
            Ok(id)
        }
    };
    for row in &mut rows {
        row.id = remap(row.id)?;
        if let Some(parent) = row.parent_id {
            row.parent_id = Some(remap(parent)?);
        }
    }
    upsert_folders_in_tx(&tx, &rows).map_err(|e| e.to_string())?;
    if let Some(seen) = seen_update {
        let mut body = String::with_capacity(seen.len() * 14);
        for id in seen {
            body.push_str(id);
            body.push('\n');
        }
        tx.execute(
            "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![META_SEEN_FOLDERS, body],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(rows.len())
}

// ── Eagle file readers ──────────────────────────────────────────────────────────────────

/// Eagle ids are 13 `[0-9A-Z]` chars (legacy libraries also have 36-char UUIDs); anything else
/// (or a path-like string) is rejected before it is joined onto `images/`.
fn is_eagle_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `images/<id>.info/metadata.json`, parsed tolerantly; `None` when missing or unreadable.
fn read_item_metadata(root: &Path, eagle_id: &str) -> Option<EagleItemMetadata> {
    if !is_eagle_id(eagle_id) {
        return None;
    }
    let path = root
        .join("images")
        .join(format!("{eagle_id}.info"))
        .join("metadata.json");
    let bytes = std::fs::read(path).ok()?;
    parse_item_metadata_bytes(&bytes).ok()
}

/// `lastModified` (ms) from the item JSON (kept in `extra` by the parser).
fn last_modified(meta: &EagleItemMetadata) -> Option<i64> {
    meta.extra.get("lastModified").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
    })
}

/// How the delta was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanSource {
    MtimeJson,
    DirScan,
}

/// The delta of one full pass.
struct DeltaScan {
    candidates: Vec<Candidate>,
    /// Ids that are tombstoned (deleted in Suzaku) and were listed again.
    tombstoned: usize,
    /// What the scan learned about which known items exist.
    presence: Presence,
    source: ScanSource,
}

/// What a scan learned about the presence of known items.
enum Presence {
    /// `mtime.json` lists these known items (not all of them: on a real library the index leaves
    /// out a few hundred thousand items that are still on disk). Absence is established by
    /// listing `images/` ([`find_gone`]), never by being absent from the index.
    Listed(ListedIds),
    /// The `images/` listing the fallback scan did anyway: known items with no folder in it.
    Unlisted(Vec<String>),
}

/// Known ids an `mtime.json` lists, as sorted 64-bit hashes (8 bytes per id instead of a
/// string). A hash collision only ever makes an id count as listed, i.e. skips one look.
#[derive(Default)]
struct ListedIds(Vec<u64>);

impl ListedIds {
    fn hash(id: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        id.hash(&mut hasher);
        hasher.finish()
    }

    fn from_hashes(mut hashes: Vec<u64>) -> Self {
        hashes.sort_unstable();
        hashes.dedup();
        Self(hashes)
    }

    fn contains(&self, id: &str) -> bool {
        self.0.binary_search(&Self::hash(id)).is_ok()
    }
}

enum LibraryScan {
    Delta(DeltaScan),
    /// `mtime.json` is present but not parseable (Eagle mid-write): skip the item delta.
    Unreadable,
}

/// Finds the delta: from `mtime.json` (parsed once, in a streaming pass — ids that did not
/// change are never allocated), or an `images/` scan when that file is missing.
fn scan_library(
    root: &Path,
    known: &HashSet<Box<str>>,
    tombstones: &HashSet<Box<str>>,
    soft_tombstones: &HashSet<Box<str>>,
    local_only: &HashSet<Box<str>>,
    watermark: i64,
) -> LibraryScan {
    let path = root.join("mtime.json");
    if !path.is_file() {
        let (candidates, tombstoned, absent) = delta_from_dir_scan(
            root,
            known,
            tombstones,
            soft_tombstones,
            local_only,
            watermark,
        );
        return LibraryScan::Delta(DeltaScan {
            candidates,
            tombstoned,
            presence: Presence::Unlisted(absent),
            source: ScanSource::DirScan,
        });
    }
    // Eagle rewrites the file every few seconds: retry a few times when it does not parse.
    let scanned = retry(3, Duration::from_millis(250), || {
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        let mut candidates = Vec::new();
        let mut tombstoned = 0usize;
        let mut listed: Vec<u64> = Vec::new();
        parse_mtime_json(&bytes, |id, ms| {
            if known.contains(id) {
                listed.push(ListedIds::hash(id));
                if ms > watermark {
                    candidates.push(Candidate {
                        eagle_id: id.to_string(),
                        stamp: Some(ms),
                        existing: true,
                    });
                }
            } else if tombstones.contains(id) || (soft_tombstones.contains(id) && ms <= watermark) {
                tombstoned += 1;
            } else {
                candidates.push(Candidate {
                    eagle_id: id.to_string(),
                    stamp: Some(ms),
                    existing: false,
                });
            }
        })?;
        Ok((candidates, tombstoned, ListedIds::from_hashes(listed)))
    });
    match scanned {
        Ok((candidates, tombstoned, listed)) => LibraryScan::Delta(DeltaScan {
            candidates,
            tombstoned,
            presence: Presence::Listed(listed),
            source: ScanSource::MtimeJson,
        }),
        Err(_) => LibraryScan::Unreadable,
    }
}

/// Parses `{"<id>": <ms>, ..., "all": <count>}`, calling `f(id, ms)` for every entry, skipping
/// `"all"`, any key that is not an Eagle id and any value that is not an integer timestamp.
/// Keys are borrowed from `bytes` (a key with escapes is not an Eagle id and is skipped).
fn parse_mtime_json<'a>(bytes: &'a [u8], f: impl FnMut(&'a str, i64)) -> Result<(), String> {
    /// A map key: borrowed from the input when it has no escapes, `None` otherwise (an escaped
    /// key is never an Eagle id).
    struct Key<'de>(Option<&'de str>);
    impl<'de> serde::Deserialize<'de> for Key<'de> {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct KeyVisitor;
            impl<'de> Visitor<'de> for KeyVisitor {
                type Value = Key<'de>;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a string key")
                }
                fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Key<'de>, E> {
                    Ok(Key(Some(v)))
                }
                fn visit_str<E>(self, _: &str) -> Result<Key<'de>, E> {
                    Ok(Key(None))
                }
            }
            d.deserialize_str(KeyVisitor)
        }
    }
    struct Entries<F>(F);
    impl<'de, F: FnMut(&'de str, i64)> Visitor<'de> for Entries<F> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON object of item id -> timestamp")
        }
        fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
            while let Some(Key(key)) = map.next_key::<Key<'de>>()? {
                let value: serde_json::Value = map.next_value()?;
                let Some(id) = key else { continue };
                if id == "all" || !is_eagle_id(id) {
                    continue;
                }
                if let Some(ms) = value.as_i64() {
                    (self.0)(id, ms);
                }
            }
            Ok(())
        }
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut de = serde_json::Deserializer::from_slice(body);
    de.deserialize_map(Entries(f)).map_err(|e| e.to_string())?;
    // Reject trailing garbage / a truncated tail the visitor may not have noticed.
    de.end().map_err(|e| e.to_string())
}

/// Fallback delta when `mtime.json` is missing: one `readdir(images/)`, then a `stat` of
/// `metadata.json` only for ids already in the database. Also reports known Eagle-origin ids
/// with no `images/<id>.info` entry.
fn delta_from_dir_scan(
    root: &Path,
    known: &HashSet<Box<str>>,
    tombstones: &HashSet<Box<str>>,
    soft_tombstones: &HashSet<Box<str>>,
    local_only: &HashSet<Box<str>>,
    watermark: i64,
) -> (Vec<Candidate>, usize, Vec<String>) {
    let images = root.join("images");
    let Ok(entries) = std::fs::read_dir(&images) else {
        return (Vec::new(), 0, Vec::new());
    };
    let ids: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name();
            let id = name.to_str()?.strip_suffix(".info")?;
            is_eagle_id(id).then(|| id.to_string())
        })
        .collect();
    let blocked = |id: &str| tombstones.contains(id) || soft_tombstones.contains(id);
    let tombstoned = ids
        .iter()
        .filter(|id| !known.contains(id.as_str()) && blocked(id))
        .count();
    let listed_known = ids.iter().filter(|id| known.contains(id.as_str())).count();
    let absent = if listed_known > 0 && listed_known < known.len() {
        let listed: HashSet<&str> = ids.iter().map(String::as_str).collect();
        known
            .iter()
            .filter(|id| !listed.contains(&***id) && !local_only.contains(&***id))
            .map(|id| id.to_string())
            .collect()
    } else {
        Vec::new()
    };
    let candidates = ids
        .into_par_iter()
        .filter_map(|id| {
            if known.contains(id.as_str()) {
                let meta = images.join(format!("{id}.info")).join("metadata.json");
                let ms = file_mtime_ms(&meta)?;
                (ms > watermark).then_some(Candidate {
                    eagle_id: id,
                    stamp: Some(ms),
                    existing: true,
                })
            } else if tombstones.contains(id.as_str()) {
                None
            } else {
                Some(Candidate {
                    eagle_id: id,
                    stamp: None,
                    existing: false,
                })
            }
        })
        .collect();
    (candidates, tombstoned, absent)
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let ms = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    i64::try_from(ms).ok()
}

fn retry<T>(
    attempts: usize,
    pause: Duration,
    mut f: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let mut last = String::new();
    for attempt in 0..attempts.max(1) {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
        if attempt + 1 < attempts {
            std::thread::sleep(pause);
        }
    }
    Err(last)
}
