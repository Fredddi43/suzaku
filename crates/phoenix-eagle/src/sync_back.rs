//! Sync to Eagle: writes what Suzaku changed back into the adopted Eagle `.library`, in Eagle's
//! own format, so Eagle opens the library with every item present and every field it understands.
//!
//! The desktop's "Sync to Another App… → Eagle" and `suzaku-cli sync-to-eagle` request this
//! operation explicitly. Ordinary edits leave the source application's files alone.
//!
//! - **Refuses while Eagle may be using the library** ([`gate`]).
//! - **Preview** ([`plan`]) counts changes without modifying the catalog or source metadata.
//!   The desktop checks proposed writes against that preview. CLI preview uses `--dry-run`.
//! - **Incremental** runs inspect queued edits, prior changes on the first pass, pending
//!   deletions and uploads. A full run checks every item and can be slow on a USB disk.
//! - **Diff-based**: an item's file is rewritten only when a field Eagle understands differs, and
//!   only those fields change; every key Suzaku does not know is kept as it is. Palettes are never
//!   rewritten for items Eagle already has (Suzaku keeps them as fractions, Eagle as percentages).
//! - **Recovery** uses a timestamped set under `<data_dir>/eagle-sync/backups/`. It holds
//!   metadata before its first rewrite and a journal of intended original and thumbnail
//!   renames. [`prune_backups`] trims old sets.
//! - **Resumable** runs publish files individually. New items are staged under `images/`
//!   with `metadata.json` written last. The run marker and pending records let a retry
//!   continue with the original backups. Cancelling can leave earlier writes in place.
//! - **Conflict checks** require separate permission to proceed with unimported changes
//!   and to overwrite conflicting item edits or deletions.
//!
//! What stays Suzaku-only (never written): AI suggestion provenance, favourites, seen flags,
//! content ratings, funscript links, undo history, Suzaku smart folders.

mod deletions;
mod files;
pub mod gate;
mod renames;
mod review;
mod uploads;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use phoenix_core::now_ms;
use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};

pub use gate::{GateOptions, eagle_in_use};
pub use review::Confirmation;

use crate::asset_name::{payload_name, safe_extension, safe_file_stem, synced_stem};
use files::{BackupSet, civil_stamp, copy_asset, plain_child, thumbnail_png, write_atomic};
use phoenix_db::layout::require_plain;

/// Why a sync did not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// Eagle may be using the library; the text says why and what to do.
    EagleRunning(String),
    /// Eagle holds changes Suzaku has not imported yet.
    EagleNewer(String),
    /// Not an Eagle library, or its files are unreadable.
    Invalid(String),
    Db(String),
    Io(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EagleRunning(m)
            | Self::EagleNewer(m)
            | Self::Invalid(m)
            | Self::Db(m)
            | Self::Io(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<rusqlite::Error> for SyncError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.to_string())
    }
}

impl From<phoenix_core::PhoenixError> for SyncError {
    fn from(e: phoenix_core::PhoenixError) -> Self {
        match e {
            phoenix_core::PhoenixError::InvalidInput(message) => Self::Invalid(message),
            other => Self::Db(other.to_string()),
        }
    }
}

impl From<std::io::Error> for SyncError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

type Result<T> = std::result::Result<T, SyncError>;

/// What a run is told.
#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// The library's Suzaku data folder (`uploads/`, and `eagle-sync/` for the ledger/backups).
    pub data_dir: PathBuf,
    /// Look at every item instead of the changed ones.
    pub full: bool,
    pub gate: GateOptions,
    /// Fingerprint of the root files shown at confirmation.
    pub expected_root: Option<[u8; 32]>,
    /// Proposed writes from a user-confirmed dry run.
    pub confirmed: Option<Confirmation>,
    /// Proceed despite unimported changes, including an explicitly reviewed root merge.
    pub allow_eagle_newer: bool,
    /// Separate permission for a conflicting item edit or deletion. This
    /// cannot override missing version evidence or an unverified upload.
    pub overwrite_conflicts: bool,
    /// The clock, for tests.
    pub now_ms: Option<i64>,
}

impl SyncOptions {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            full: false,
            gate: GateOptions::default(),
            expected_root: None,
            confirmed: None,
            allow_eagle_newer: false,
            overwrite_conflicts: false,
            now_ms: None,
        }
    }
}

/// Progress of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub phase: &'static str,
    pub done: usize,
    pub total: usize,
}

/// One item in a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedItem {
    pub item_id: i64,
    pub eagle_id: String,
    pub name: String,
    /// The Eagle fields that differ (or `"new"`, `"deleted"`).
    pub fields: Vec<String>,
}

/// Changes in Eagle that Suzaku has not imported.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EagleNewer {
    /// Items whose Eagle `lastModified` differs from what Suzaku last read (or that Suzaku has
    /// never seen).
    pub items: usize,
    /// More than this were not counted.
    pub capped: bool,
    /// The pending root merge could overwrite external folder or tag-group edits.
    pub root_changed: bool,
}

impl EagleNewer {
    pub fn summary(&self) -> String {
        let items = format!(
            "{}{} item{}",
            self.items,
            if self.capped { "+" } else { "" },
            if self.items == 1 { "" } else { "s" }
        );
        let what = match (self.root_changed, self.items) {
            (true, 0) => "folder or tag group metadata".to_string(),
            (true, _) => format!("{items} and folder or tag group metadata"),
            (false, _) => items,
        };
        format!("Eagle has changes to {what} that Suzaku has not imported.")
    }
}

/// Exact count with a bounded set of examples for the UI and CLI. A large
/// library can have millions of changed items on the first pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counted<T> {
    total: usize,
    pub examples: Vec<T>,
}

impl<T> Default for Counted<T> {
    fn default() -> Self {
        Self {
            total: 0,
            examples: Vec::new(),
        }
    }
}

impl<T> Counted<T> {
    pub fn len(&self) -> usize {
        self.total
    }
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
    fn push(&mut self, entry: T) {
        self.total += 1;
        if self.examples.len() < 200 {
            self.examples.push(entry);
        }
    }
    fn discard_last(&mut self) {
        self.total = self.total.saturating_sub(1);
        self.examples.truncate(self.total);
    }
}

impl<T> FromIterator<T> for Counted<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut rows = Self::default();
        for row in iter {
            rows.push(row);
        }
        rows
    }
}

impl<T> From<Vec<T>> for Counted<T> {
    fn from(rows: Vec<T>) -> Self {
        rows.into_iter().collect()
    }
}

/// What a sync would do (a dry run) or did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncPlan {
    pub root_digest: [u8; 32],
    pub confirmation: Confirmation,
    pub resume_pending: bool,
    pub new_items: Counted<PlannedItem>,
    pub changed_items: Counted<PlannedItem>,
    /// Items Suzaku deleted that Eagle still has (they go to Eagle's trash).
    pub deleted_items: Counted<PlannedItem>,
    /// Conflicting source versions, unknown deletions or colliding uploads.
    pub conflicts: Counted<PlannedItem>,
    /// Conflicts eligible for a separate preview of replacements.
    pub conflicting_edits: Counted<PlannedItem>,
    pub conflicting_deletions: Counted<PlannedItem>,
    pub overwrite_conflicts: bool,
    /// Items listed as changed whose files Eagle does not have (nothing to write).
    pub missing_in_eagle: usize,
    /// Items whose files could not be read, with the reason.
    pub unreadable: Counted<(String, String)>,
    pub new_folders: usize,
    pub folders_changed: bool,
    pub tag_groups_changed: bool,
    pub checked_items: usize,
    pub eagle_newer: Option<EagleNewer>,
    pub eagle_in_use: Option<String>,
}

impl SyncPlan {
    pub fn can_override_items(&self) -> bool {
        !self.conflicting_edits.is_empty() || !self.conflicting_deletions.is_empty()
    }

    /// Nothing to write.
    pub fn is_empty(&self) -> bool {
        !self.resume_pending
            && self.new_items.is_empty()
            && self.changed_items.is_empty()
            && self.deleted_items.is_empty()
            && !self.folders_changed
            && !self.tag_groups_changed
    }

    /// One line for the confirmation dialog.
    pub fn summary(&self) -> String {
        if self.is_empty() {
            return if self.unreadable.is_empty()
                && self.conflicts.is_empty()
                && self.missing_in_eagle == 0
            {
                "Eagle already has everything.".to_string()
            } else {
                "No changes can be written right now.".to_string()
            };
        }
        let mut parts = Vec::new();
        if self.resume_pending {
            parts.push("Resume interrupted sync".into());
        }
        if !self.new_items.is_empty() {
            parts.push(format!("{} new", self.new_items.len()));
        }
        if !self.changed_items.is_empty() {
            parts.push(format!("{} changed", self.changed_items.len()));
        }
        if !self.deleted_items.is_empty() {
            parts.push(format!("{} deleted", self.deleted_items.len()));
        }
        if self.new_folders > 0 {
            parts.push(format!("{} new folders", self.new_folders));
        } else if self.folders_changed {
            parts.push("folders updated".to_string());
        }
        if self.tag_groups_changed {
            parts.push("tag groups updated".to_string());
        }
        parts.join(" · ")
    }
}

/// What a real run did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub new_items: usize,
    pub changed_items: usize,
    pub deleted_items: usize,
    pub folders_written: bool,
    pub tag_groups_written: bool,
    pub conflicts: usize,
    /// Items skipped with the reason (file unreadable, name taken, …).
    pub skipped: Counted<(String, String)>,
    pub backup_dir: Option<PathBuf>,
    pub cancelled: bool,
    /// An interrupted run was continued.
    pub resumed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    DryRun,
    Apply,
}

/// Dry run: what a sync would do.
pub fn plan(
    db: &Path,
    root: &Path,
    opts: &SyncOptions,
    progress: &mut dyn FnMut(&Progress),
    cancel: &AtomicBool,
) -> Result<SyncPlan> {
    run(Mode::DryRun, db, root, opts, progress, cancel).map(|(plan, _)| plan)
}

/// The real run. Refuses while Eagle may be using the library.
pub fn apply(
    db: &Path,
    root: &Path,
    opts: &SyncOptions,
    progress: &mut dyn FnMut(&Progress),
    cancel: &AtomicBool,
) -> Result<(SyncPlan, SyncReport)> {
    run(Mode::Apply, db, root, opts, progress, cancel)
}

/// Removes the oldest backup sets beyond the newest `keep`; returns how many were removed.
pub fn prune_backups(data_dir: &Path, keep: usize) -> usize {
    let Ok(dir) = plain_child(data_dir, Path::new("eagle-sync/backups")) else {
        return 0;
    };
    if !dir.is_dir() {
        return 0;
    }
    let ledger = Ledger::new(data_dir);
    let Ok(_lock) = ledger.lock() else { return 0 };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut sets: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(backup_name)
                && require_plain(p).is_ok()
                && p.is_dir()
        })
        .collect();
    sets.sort();
    let Ok(in_progress) = ledger.resumed_dir() else {
        return 0;
    };
    let excess = sets.len().saturating_sub(keep);
    let mut removed = 0;
    for set in sets.into_iter().take(excess) {
        if in_progress.as_deref() == Some(set.as_path()) {
            continue;
        }
        if std::fs::remove_dir_all(&set).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The backup sets that exist, oldest first, with their sizes in bytes.
pub fn list_backups(data_dir: &Path) -> Vec<(PathBuf, u64)> {
    fn size(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| require_plain(&e.path()).is_ok())
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() => size(&e.path()),
                Ok(m) => m.len(),
                Err(_) => 0,
            })
            .sum()
    }
    let Ok(dir) = plain_child(data_dir, Path::new("eagle-sync/backups")) else {
        return Vec::new();
    };
    let mut sets: Vec<PathBuf> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            require_plain(p).is_ok()
                && p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(backup_name)
        })
        .collect();
    sets.sort();
    sets.into_iter()
        .map(|p| {
            let s = size(&p);
            (p, s)
        })
        .collect()
}

/// When the last completed sync finished (ms), if one did.
pub fn last_sync_ms(data_dir: &Path) -> Option<i64> {
    read_json(&data_dir.join("eagle-sync").join("state.json"))?
        .get("last_sync_ms")?
        .as_i64()
}

// ── Database side ─────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Serialize)]
struct DbItem {
    id: i64,
    eagle_id: String,
    name: String,
    ext: String,
    kind: String,
    size: i64,
    width: i64,
    height: i64,
    duration_ms: Option<i64>,
    created: i64,
    modified: i64,
    rating: i64,
    trashed: Option<i64>,
    missing: bool,
    url: String,
    annotation: String,
    extra: Option<Map<String, Value>>,
    tags: Vec<String>,
    /// Eagle folder ids (new folders carry their planned id).
    folders: Vec<String>,
    palettes: Vec<([u8; 3], f64)>,
    /// The item's comments as Eagle objects (`item_comments`), for a new item.
    comments: Vec<Value>,
    /// Suzaku's comment changes not yet in Eagle: changed comments and deleted ids. They are
    /// applied to Eagle's current array; Eagle's other comments stay as they are.
    pending_comments: Option<phoenix_db::comments::PendingComments>,
}

#[derive(Debug, Clone)]
struct DbFolder {
    id: i64,
    eagle_id: Option<String>,
    parent: Option<i64>,
    name: String,
    description: String,
    tags: Vec<String>,
    modified: i64,
    sort: i64,
    icon: Option<String>,
}

fn open_db(db: &Path, mode: Mode) -> Result<rusqlite::Connection> {
    let flags = if mode == Mode::Apply {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let conn = rusqlite::Connection::open_with_flags(db, flags)?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    Ok(conn)
}

fn meta_value(conn: &rusqlite::Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM schema_meta WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

/// `ids` as the JSON array `json_each` reads, so one statement covers a whole chunk.
fn json_ids<T: serde::Serialize>(ids: &[T]) -> String {
    serde_json::to_string(ids).expect("ids serialize")
}

/// Loads the items of one chunk (at most a few hundred ids) with four statements in all: the
/// rows, then their confirmed tags, folders and palettes. Items keep the order of `ids`;
/// missing ids are skipped.
fn load_items(
    conn: &rusqlite::Connection,
    ids: &[i64],
    folder_eagle: &HashMap<i64, String>,
) -> Result<Vec<DbItem>> {
    let list = json_ids(ids);
    let mut by_id: HashMap<i64, DbItem> = HashMap::with_capacity(ids.len());
    let mut rows = conn.prepare_cached(
        "SELECT id, eagle_id, name, ext, kind, size_bytes, width, height, duration_ms,
                    created_at_ms, modified_at_ms, rating, trashed_at_ms, url, annotation,
                    eagle_extra_json, suzaku_edited
           FROM items WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let loaded = rows.query_map([&list], |r| {
        let extra: Option<String> = r.get(15)?;
        Ok(DbItem {
            id: r.get(0)?,
            eagle_id: r.get(1)?,
            name: r.get(2)?,
            ext: r.get(3)?,
            kind: r.get(4)?,
            size: r.get(5)?,
            width: r.get(6)?,
            height: r.get(7)?,
            duration_ms: r.get(8)?,
            created: r.get(9)?,
            modified: r.get(10)?,
            rating: r.get(11)?,
            // A drive hiccup can flag an item missing without the
            // user trashing it. Never mirror this into the source.
            trashed: if r.get::<_, i64>(16)? & 48 == 32 {
                None
            } else {
                r.get(12)?
            },
            missing: r.get::<_, i64>(16)? & 48 == 32,
            url: r.get::<_, Option<String>>(13)?.unwrap_or_default(),
            annotation: r.get::<_, Option<String>>(14)?.unwrap_or_default(),
            extra: extra
                .map(|s| serde_json::from_str::<Map<String, Value>>(&s))
                .transpose()
                .map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        15,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
            tags: Vec::new(),
            folders: Vec::new(),
            palettes: Vec::new(),
            comments: Vec::new(),
            pending_comments: None,
        })
    })?;
    for item in loaded {
        let item = item?;
        by_id.insert(item.id, item);
    }
    if by_id.is_empty() {
        return Ok(Vec::new());
    }

    let mut tag_stmt = conn.prepare_cached(
        "SELECT it.item_id, t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id
          WHERE it.item_id IN (SELECT value FROM json_each(?1)) AND it.suggested = 0
          ORDER BY it.item_id, t.name",
    )?;
    for row in tag_stmt.query_map([&list], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, name) = row?;
        if let Some(item) = by_id.get_mut(&id) {
            item.tags.push(name);
        }
    }
    let mut folder_stmt = conn.prepare_cached(
        "SELECT item_id, folder_id FROM item_folders
          WHERE item_id IN (SELECT value FROM json_each(?1)) ORDER BY item_id, folder_id",
    )?;
    for row in folder_stmt.query_map([&list], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (id, folder) = row?;
        if let Some(item) = by_id.get_mut(&id) {
            let folder = folder_eagle.get(&folder).cloned().ok_or_else(|| {
                SyncError::Invalid("The folder list changed. Preview the sync again.".into())
            })?;
            item.folders.push(folder);
        }
    }
    let mut palette_stmt = conn.prepare_cached(
        "SELECT item_id, r, g, b, ratio FROM item_palettes
          WHERE item_id IN (SELECT value FROM json_each(?1)) ORDER BY item_id, rank",
    )?;
    for row in palette_stmt.query_map([&list], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            [r.get::<_, u8>(1)?, r.get::<_, u8>(2)?, r.get::<_, u8>(3)?],
            r.get::<_, f64>(4)?,
        ))
    })? {
        let (id, rgb, ratio) = row?;
        if let Some(item) = by_id.get_mut(&id) {
            item.palettes.push((rgb, ratio));
        }
    }
    let item_ids: Vec<phoenix_core::ItemId> = by_id
        .keys()
        .filter_map(|id| u32::try_from(*id).ok().map(phoenix_core::ItemId))
        .collect();
    for (id, pending) in phoenix_db::comments::pending_for_items(conn, &item_ids)? {
        if let Some(item) = by_id.get_mut(&i64::from(id.0)) {
            item.pending_comments = Some(pending);
        }
    }
    for (id, comments) in phoenix_db::comments::comments_for_items(conn, &item_ids)? {
        if let Some(item) = by_id.get_mut(&i64::from(id.0)) {
            item.comments = comments
                .iter()
                .map(phoenix_db::comments::to_eagle_value)
                .collect();
        }
    }
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

fn load_folders(conn: &rusqlite::Connection) -> Result<Vec<DbFolder>> {
    let mut stmt = conn.prepare(
        "SELECT id, eagle_id, parent_id, name, description, tags_json, modified_at_ms, sort_order, eagle_extra_json
           FROM folders ORDER BY id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let tags: String = r.get(5)?;
            let extra: Option<String> = r.get(8)?;
            Ok(DbFolder {
                id: r.get(0)?,
                eagle_id: r.get(1)?,
                parent: r.get(2)?,
                name: r.get(3)?,
                description: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                tags: serde_json::from_str(&tags).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        5,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                modified: r.get(6)?,
                sort: r.get(7)?,
                icon: extra
                    .as_deref()
                    .and_then(phoenix_core::Folder::icon_from_extra_json),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn random_entropy() -> [u8; 5] {
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.write_u64(u64::try_from(now_ms()).unwrap_or(0));
    let v = hasher.finish().to_le_bytes();
    [v[0], v[1], v[2], v[3], v[4]]
}

fn new_eagle_id(taken: &HashSet<String>, now: i64) -> String {
    loop {
        let id = phoenix_core::eagle_style_id(u64::try_from(now).unwrap_or(0), &random_entropy());
        if !taken.contains(&id) {
            return id;
        }
    }
}

// ── JSON helpers ──────────────────────────────────────────────────────────────────────────

fn read_json(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(bytes).ok()
}

/// Reads a JSON file Eagle may be rewriting: one retry on a torn read.
fn read_json_retry(path: &Path) -> Result<Value> {
    read_json_with_digest(path).map(|(value, _)| value)
}

fn read_json_with_digest(path: &Path) -> Result<(Value, blake3::Hash)> {
    for attempt in 0..2 {
        require_plain(path)?;
        match std::fs::read(path) {
            Ok(bytes) => {
                let payload = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                match serde_json::from_slice::<Value>(payload) {
                    Ok(v) => return Ok((v, blake3::hash(&bytes))),
                    Err(e) if attempt == 1 => {
                        return Err(SyncError::Invalid(format!("{}: {e}", path.display())));
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
                }
            }
            Err(e) => return Err(SyncError::Io(format!("{}: {e}", path.display()))),
        }
    }
    unreachable!()
}

fn json_bytes(v: &Value) -> Result<Vec<u8>> {
    serde_json::to_vec(v).map_err(|e| SyncError::Invalid(e.to_string()))
}

fn str_of<'a>(m: &'a Map<String, Value>, key: &str) -> &'a str {
    m.get(key).and_then(Value::as_str).unwrap_or("")
}

fn string_list(m: &Map<String, Value>, key: &str) -> Vec<String> {
    m.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ── Item diff ─────────────────────────────────────────────────────────────────────────────

/// A planned field change; `None` removes the key.
type Change = (&'static str, Option<Value>);

/// Only validate fields we are about to replace. Untouched fields keep
/// their original JSON values.
fn unsupported_field(meta: &Map<String, Value>, changes: &[Change]) -> Option<&'static str> {
    if meta
        .get("lastModified")
        .is_some_and(|v| v.as_i64().is_none_or(|n| !(0..i64::MAX).contains(&n)))
    {
        return Some("lastModified");
    }
    changes.iter().find_map(|&(field, _)| {
        let old = meta.get(field)?;
        let recognized = match field {
            "tags" | "folders" => list_of_strings(old),
            "name" => old.is_string(),
            "url" | "annotation" => old.is_null() || old.is_string(),
            "comments" => old.is_null() || old.is_array(),
            "isDeleted" => old.is_boolean(),
            "star" | "width" | "height" | "deletedTime" => {
                old.is_null()
                    || old.as_u64().is_some()
                    || old.as_str().is_some_and(|s| s.parse::<u64>().is_ok())
            }
            "duration" => {
                old.is_null()
                    || old.is_number()
                    || old
                        .as_str()
                        .is_some_and(|s| s.parse::<f64>().is_ok_and(f64::is_finite))
            }
            _ => false,
        };
        (!recognized).then_some(field)
    })
}

/// Keeps what Eagle has that Suzaku does not know about, drops what Suzaku removed, appends what
/// Suzaku added (in Suzaku's order).
fn merge_list(existing: &[String], desired: &[String], known: &HashSet<String>) -> Vec<String> {
    let want: HashSet<&String> = desired.iter().collect();
    let mut out: Vec<String> = existing
        .iter()
        .filter(|e| want.contains(e) || !known.contains(*e))
        .cloned()
        .collect();
    for d in desired {
        if !out.contains(d) {
            out.push(d.clone());
        }
    }
    out
}

fn diff_existing(
    meta: &Map<String, Value>,
    item: &DbItem,
    known_tags: &HashSet<String>,
    known_folders: &HashSet<String>,
) -> (Vec<Change>, Option<(String, String)>) {
    let mut changes: Vec<Change> = Vec::new();
    let mut rename = None;
    let old = str_of(meta, "name");
    // Leave an imported display name untouched until it actually changes.
    if old != item.name {
        let name = synced_stem(&item.name, &item.ext);
        if old != name {
            changes.push(("name", Some(json!(name))));
            rename = Some((old.to_string(), name));
        }
    }
    let tags = merge_list(&string_list(meta, "tags"), &item.tags, known_tags);
    if tags != string_list(meta, "tags") {
        changes.push(("tags", Some(json!(tags))));
    }
    let folders = merge_list(&string_list(meta, "folders"), &item.folders, known_folders);
    if folders != string_list(meta, "folders") {
        changes.push(("folders", Some(json!(folders))));
    }
    let deleted = meta
        .get("isDeleted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let want_deleted = item.trashed.is_some();
    if !item.missing && deleted != want_deleted {
        changes.push(("isDeleted", Some(json!(want_deleted))));
        changes.push((
            "deletedTime",
            want_deleted.then(|| json!(item.trashed.unwrap_or_default())),
        ));
    }
    if str_of(meta, "url") != item.url {
        changes.push(("url", Some(json!(item.url))));
    }
    if str_of(meta, "annotation") != item.annotation {
        changes.push(("annotation", Some(json!(item.annotation))));
    }
    // Only Suzaku's pending comment changes are applied, to Eagle's current array: comments
    // added or changed in Eagle since the last import stay.
    if let Some((changed, deleted)) = &item.pending_comments {
        let current = meta.get("comments").cloned().unwrap_or(Value::Null);
        let merged = phoenix_db::comments::merge_into_eagle(
            phoenix_core::ItemId(u32::try_from(item.id).unwrap_or(u32::MAX)),
            &current,
            changed,
            deleted,
        );
        let empty = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
        if !(empty(&merged) && empty(&current)) && merged != current {
            changes.push(("comments", Some(merged)));
        }
    }
    let star = meta.get("star").and_then(Value::as_i64).unwrap_or(0);
    if star != item.rating {
        changes.push(("star", (item.rating > 0).then(|| json!(item.rating))));
    }
    // Eagle's file-derived fields are only filled in when Eagle has none.
    for (key, value) in [("width", item.width), ("height", item.height)] {
        if value > 0 && meta.get(key).and_then(Value::as_i64).unwrap_or(0) == 0 {
            changes.push((key, Some(json!(value))));
        }
    }
    if let Some(ms) = item.duration_ms
        && meta.get("duration").and_then(Value::as_f64).is_none()
    {
        changes.push(("duration", Some(json!(ms as f64 / 1000.0))));
    }
    (changes, rename)
}

fn palette_json(item: &DbItem) -> Value {
    // Suzaku keeps swatch ratios as fractions, Eagle as percentages.
    Value::Array(
        item.palettes
            .iter()
            .map(|(c, r)| json!({ "color": c, "ratio": crate::parser::palette_percent(*r) }))
            .collect(),
    )
}

fn new_item_metadata(item: &DbItem, name: &str, has_thumb: bool, now: i64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), json!(item.eagle_id));
    m.insert("name".into(), json!(name));
    m.insert("size".into(), json!(item.size.max(0)));
    m.insert("btime".into(), json!(item.created));
    m.insert("mtime".into(), json!(item.modified));
    m.insert("ext".into(), json!(item.ext.to_lowercase()));
    m.insert("tags".into(), json!(item.tags));
    m.insert("folders".into(), json!(item.folders));
    m.insert("isDeleted".into(), json!(item.trashed.is_some()));
    if let Some(t) = item.trashed {
        m.insert("deletedTime".into(), json!(t));
    }
    m.insert("url".into(), json!(item.url));
    m.insert("annotation".into(), json!(item.annotation));
    m.insert("modificationTime".into(), json!(item.created));
    m.insert("lastModified".into(), json!(now));
    if item.width > 0 && item.height > 0 {
        m.insert("width".into(), json!(item.width));
        m.insert("height".into(), json!(item.height));
    }
    if item.kind == "video" && item.width > 0 && item.height > 0 {
        m.insert("resolutionWidth".into(), json!(item.width));
        m.insert("resolutionHeight".into(), json!(item.height));
    }
    if let Some(ms) = item.duration_ms {
        m.insert("duration".into(), json!(ms as f64 / 1000.0));
    }
    if item.rating > 0 {
        m.insert("star".into(), json!(item.rating));
    }
    if !item.palettes.is_empty() {
        m.insert("palettes".into(), palette_json(item));
    }
    if !item.comments.is_empty() {
        m.insert("comments".into(), Value::Array(item.comments.clone()));
    }
    if !has_thumb {
        m.insert("noThumbnail".into(), json!(true));
    }
    if item.kind == "other" {
        m.insert("noPreview".into(), json!(true));
    }
    m
}

// ── Root metadata ─────────────────────────────────────────────────────────────────────────

/// Nearest Eagle icon colour name for a `#rrggbb` tint.
pub fn eagle_color_name(hex: &str) -> Option<&'static str> {
    const NAMES: &[(&str, [i32; 3])] = &[
        ("red", [0xf4, 0x43, 0x36]),
        ("orange", [0xff, 0x98, 0x00]),
        ("yellow", [0xff, 0xeb, 0x3b]),
        ("green", [0x4c, 0xaf, 0x50]),
        ("aqua", [0x00, 0xbc, 0xd4]),
        ("blue", [0x21, 0x96, 0xf3]),
        ("purple", [0x9c, 0x27, 0xb0]),
        ("pink", [0xe9, 0x1e, 0x63]),
    ];
    let h = hex.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let v = i32::from_str_radix(h, 16).ok()?;
    let rgb = [(v >> 16) & 255, (v >> 8) & 255, v & 255];
    NAMES
        .iter()
        .min_by_key(|(_, c)| (0..3).map(|i| (c[i] - rgb[i]).pow(2)).sum::<i32>())
        .map(|(n, _)| *n)
}

/// The `#rrggbb` hex of an Eagle icon colour name (`red`, `aqua`, …).
pub fn eagle_color_hex(name: &str) -> Option<&'static str> {
    Some(match name {
        "red" => "#f44336",
        "orange" => "#ff9800",
        "yellow" => "#ffeb3b",
        "green" => "#4caf50",
        "aqua" => "#00bcd4",
        "blue" => "#2196f3",
        "purple" => "#9c27b0",
        "pink" => "#e91e63",
        "teal" => "#009688",
        _ => return None,
    })
}

struct RootBuild {
    folders: Value,
    tags_groups: Value,
    new_folders: usize,
    folders_changed: bool,
    tag_groups_changed: bool,
}

struct FolderCtx<'a> {
    db: &'a [DbFolder],
    children: HashMap<Option<i64>, Vec<usize>>,
    eagle_ids: &'a HashMap<i64, String>,
    db_eagle: HashSet<String>,
    existing_by_id: FolderIndex<'a>,
    colors: HashMap<i64, String>,
    now: i64,
}

type FolderIndex<'a> = HashMap<&'a str, &'a Map<String, Value>>;

fn list_of_strings(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|list| list.iter().all(Value::is_string))
}

/// Never rebuild a tree with ambiguous identities or discard an unfamiliar
/// representation of a field we would replace. Extra keys remain opaque.
fn index_existing<'a>(nodes: &'a [Value], out: &mut FolderIndex<'a>) -> Result<()> {
    for node in nodes {
        let invalid =
            || SyncError::Invalid("An Eagle folder is malformed or has a duplicate ID.".into());
        let m = node.as_object().ok_or_else(invalid)?;
        let id = m
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(invalid)?;
        if out.insert(id, m).is_some()
            || !m.get("name").is_some_and(Value::is_string)
            || m.get("tags").is_some_and(|v| !list_of_strings(v))
            || m.get("description").is_some_and(|v| !v.is_string())
            || m.get("modificationTime")
                .is_some_and(|v| v.as_i64().is_none())
        {
            return Err(invalid());
        }
        if let Some(children) = m.get("children") {
            index_existing(children.as_array().ok_or_else(invalid)?, out)?;
        }
    }
    Ok(())
}

/// A folder retained only in Eagle can still contain a child that Suzaku
/// moved elsewhere. The rebuilt branch owns that child's entire subtree.
fn retain_eagle_only(node: &mut Value, known: &HashSet<String>) -> bool {
    if node
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| known.contains(id))
    {
        return false;
    }
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        children.retain_mut(|child| retain_eagle_only(child, known));
    }
    true
}

/// The reader permits at most 127 nested JSON containers. Moving a shallow
/// folder with a deep Eagle-only subtree can also exceed that limit.
fn fits_reader(value: &Value, remaining: usize) -> bool {
    match value {
        Value::Array(a) => remaining > 0 && a.iter().all(|v| fits_reader(v, remaining - 1)),
        Value::Object(m) => remaining > 0 && m.values().all(|v| fits_reader(v, remaining - 1)),
        _ => true,
    }
}

/// The children of `parent` as Eagle nodes: Suzaku's folders in Suzaku's order, then whatever
/// Eagle has at that level that Suzaku has never heard of.
fn build_level(
    ctx: &FolderCtx<'_>,
    parent: Option<i64>,
    existing_children: &[Value],
    depth: usize,
) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let ids: &[usize] = ctx.children.get(&parent).map_or(&[], Vec::as_slice);
    // Each folder adds an object and a children array to the root object
    // and folders array. Do not produce a file our JSON reader cannot open.
    if depth > 62 && !ids.is_empty() {
        return Err(SyncError::Invalid(
            "This folder tree is too deep for Eagle sync. Move a branch closer to the root.".into(),
        ));
    }
    for &ix in ids {
        let f = &ctx.db[ix];
        let eid = ctx.eagle_ids.get(&f.id).cloned().unwrap_or_default();
        let existing = ctx.existing_by_id.get(eid.as_str()).copied();
        let mut node = existing
            .map(|m| {
                m.iter()
                    .filter(|(k, _)| k.as_str() != "children")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("password".into(), json!(""));
                m.insert("passwordTips".into(), json!(""));
                m
            });
        let existing_kids = existing
            .and_then(|m| m.get("children"))
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let children = build_level(ctx, Some(f.id), existing_kids, depth + 1)?;
        let mut changed = existing.is_none();
        let set = |node: &mut Map<String, Value>, key: &str, value: Value, changed: &mut bool| {
            if node.get(key) != Some(&value) {
                *changed = true;
                node.insert(key.to_string(), value);
            }
        };
        set(&mut node, "id", json!(eid), &mut changed);
        set(&mut node, "name", json!(f.name), &mut changed);
        set(&mut node, "description", json!(f.description), &mut changed);
        // Folder auto-tags: Eagle's and Suzaku's agree unless Suzaku changed them.
        let existing_tags = existing.map(|m| string_list(m, "tags"));
        if existing_tags.as_ref() != Some(&f.tags) {
            set(&mut node, "tags", json!(f.tags), &mut changed);
        }
        changed |= children != existing_kids;
        node.insert("children".into(), Value::Array(children));
        if let Some(hex) = ctx.colors.get(&f.id)
            && let Some(want) = eagle_color_name(hex)
        {
            let have = node.get("iconColor").and_then(Value::as_str);
            let same = have == Some(want)
                || have
                    .and_then(eagle_color_hex)
                    .is_some_and(|h| eagle_color_name(h) == Some(want));
            if !same {
                set(&mut node, "iconColor", json!(want), &mut changed);
            }
        }
        match f.icon.as_deref() {
            Some(want) => {
                if node.get("icon").and_then(Value::as_str) != Some(want) {
                    set(&mut node, "icon", json!(want), &mut changed);
                }
            }
            None => {
                if node
                    .get("icon")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    node.remove("icon");
                    changed = true;
                }
            }
        }
        if changed {
            let previous = node
                .get("modificationTime")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            node.insert(
                "modificationTime".into(),
                json!(
                    f.modified
                        .max(previous)
                        .max(if existing.is_none() { ctx.now } else { 0 })
                ),
            );
        } else if !node.contains_key("modificationTime") {
            node.insert("modificationTime".into(), json!(ctx.now));
        }
        out.push(Value::Object(node));
    }
    // What only Eagle knows (made in Eagle after the last import, or deleted in Suzaku).
    for existing in existing_children {
        if let Some(m) = existing.as_object()
            && let Some(id) = m.get("id").and_then(Value::as_str)
            && !ctx.db_eagle.contains(id)
        {
            let mut retained = existing.clone();
            retain_eagle_only(&mut retained, &ctx.db_eagle);
            out.push(retained);
        }
    }
    Ok(out)
}

fn build_root(
    conn: &rusqlite::Connection,
    root_meta: &Map<String, Value>,
    folders: &[DbFolder],
    eagle_ids: &HashMap<i64, String>,
    existing_by_id: FolderIndex<'_>,
    new_folders: usize,
    review: &mut review::Check<'_>,
) -> Result<RootBuild> {
    let existing_folders = root_meta
        .get("folders")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut children: HashMap<Option<i64>, Vec<usize>> = HashMap::new();
    let by_id: HashSet<i64> = folders.iter().map(|f| f.id).collect();
    for (ix, f) in folders.iter().enumerate() {
        // An orphan (parent missing) is treated as top level, as the exporter does not drop it.
        let parent = f.parent.filter(|p| by_id.contains(p));
        children.entry(parent).or_default().push(ix);
    }
    for list in children.values_mut() {
        list.sort_by_key(|&ix| (folders[ix].sort, folders[ix].id));
    }
    let colors: HashMap<i64, String> = meta_value(conn, "folder_colors_json")?
        .and_then(|s| serde_json::from_str::<HashMap<String, String>>(&s).ok())
        .map(|m| {
            m.into_iter()
                .filter_map(|(k, v)| k.parse().ok().map(|k| (k, v)))
                .collect()
        })
        .unwrap_or_default();
    let ctx = FolderCtx {
        db: folders,
        children,
        eagle_ids,
        db_eagle: eagle_ids.values().cloned().collect(),
        existing_by_id,
        colors,
        now: review.root_time(),
    };
    let tree = build_level(&ctx, None, existing_folders, 1)?;
    let mut emitted = FolderIndex::new();
    index_existing(&tree, &mut emitted)?;
    if ctx.db_eagle.len() != folders.len()
        || ctx
            .db_eagle
            .iter()
            .any(|id| !emitted.contains_key(id.as_str()))
        || ctx
            .existing_by_id
            .keys()
            .any(|id| !emitted.contains_key(id))
    {
        return Err(SyncError::Invalid(
            "The folder tree has a cycle or a missing folder. Check the hierarchy before syncing."
                .into(),
        ));
    }
    let folders_changed = tree != existing_folders;
    let new_tree = Value::Array(tree);
    if !fits_reader(&new_tree, 126) {
        return Err(SyncError::Invalid(
            "Moving this folder would make the Eagle metadata too deeply nested.".into(),
        ));
    }

    // Tag groups.
    let existing_groups: Vec<Value> = root_meta
        .get("tagsGroups")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut groups: Vec<Value> = existing_groups.clone();
    if groups.iter().any(|g| {
        !g.get("name").is_some_and(Value::is_string)
            || g.get("tags").is_some_and(|v| !list_of_strings(v))
    }) {
        return Err(SyncError::Invalid(
            "An Eagle tag group is malformed.".into(),
        ));
    }
    // Suzaku currently represents just one group per tag. A round trip must
    // not silently discard other memberships that only Eagle can represent.
    let mut grouped = HashSet::new();
    let mut overlapping = HashSet::new();
    for group in &existing_groups {
        for name in group["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !grouped.insert(name) {
                overlapping.insert(name);
            }
        }
    }
    let mut taken: HashSet<String> = groups
        .iter()
        .filter_map(|g| g.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut stmt = conn.prepare("SELECT id, name, color_hex FROM tag_groups ORDER BY id")?;
    let db_groups: Vec<(i64, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut tag_stmt = conn.prepare("SELECT name, group_id FROM tags")?;
    let tag_rows: Vec<(String, Option<i64>)> = tag_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut tags_of: HashMap<i64, Vec<String>> = HashMap::new();
    let mut group_of_tag: HashMap<&str, Option<i64>> = HashMap::new();
    for (name, group) in &tag_rows {
        group_of_tag.insert(name.as_str(), *group);
        if let Some(g) = group {
            tags_of.entry(*g).or_default().push(name.clone());
        }
    }
    for list in tags_of.values_mut() {
        list.sort();
    }
    for (gid, name, color_hex) in &db_groups {
        let desired = tags_of.get(gid).cloned().unwrap_or_default();
        let pos = groups
            .iter()
            .position(|g| g.get("name").and_then(Value::as_str) == Some(name));
        match pos {
            Some(ix) => {
                let Some(g) = groups[ix].as_object_mut() else {
                    continue;
                };
                let existing_tags = string_list(g, "tags");
                let merged: Vec<String> = {
                    let want: HashSet<&String> = desired.iter().collect();
                    let mut out: Vec<String> = existing_tags
                        .iter()
                        .filter(|t| {
                            overlapping.contains(t.as_str())
                                || match group_of_tag.get(t.as_str()) {
                                    // A tag Suzaku has put in another group (or none) leaves this one.
                                    Some(Some(other)) => other == gid || want.contains(t),
                                    Some(None) => want.contains(t),
                                    None => true,
                                }
                        })
                        .cloned()
                        .collect();
                    for t in &desired {
                        if !out.contains(t) {
                            out.push(t.clone());
                        }
                    }
                    out
                };
                if merged != existing_tags {
                    g.insert("tags".into(), json!(merged));
                }
                let have = g.get("color").and_then(Value::as_str);
                let same = have.is_none() && color_hex.is_empty()
                    || have.is_some_and(|c| {
                        let hex = eagle_color_hex(&c.to_lowercase())
                            .map_or_else(|| c.to_lowercase(), str::to_string);
                        hex == color_hex.to_lowercase()
                    });
                if !same && let Some(name) = eagle_color_name(color_hex) {
                    g.insert("color".into(), json!(name));
                }
            }
            None => {
                let id = review.allocate(&taken)?;
                taken.insert(id.clone());
                let mut g = Map::new();
                g.insert("id".into(), json!(id));
                g.insert("name".into(), json!(name));
                g.insert("tags".into(), json!(desired));
                if let Some(c) = eagle_color_name(color_hex) {
                    g.insert("color".into(), json!(c));
                }
                groups.push(Value::Object(g));
            }
        }
    }
    let tag_groups_changed = groups != existing_groups;
    Ok(RootBuild {
        folders: new_tree,
        tags_groups: Value::Array(groups),
        new_folders,
        folders_changed,
        tag_groups_changed,
    })
}

// ── The run ───────────────────────────────────────────────────────────────────────────────

struct Ledger {
    dir: PathBuf,
}

impl Ledger {
    fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("eagle-sync"),
        }
    }
    fn lock(&self) -> Result<std::fs::File> {
        std::fs::create_dir_all(&self.dir)?;
        let path = plain_child(&self.dir, Path::new("sync.lock"))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()
            .map_err(|_| SyncError::Io("A sync is already running for this library.".into()))?;
        Ok(file)
    }

    fn resumed_dir(&self) -> Result<Option<PathBuf>> {
        let marker = plain_child(&self.dir, Path::new("run.json"))?;
        if !marker.try_exists()? {
            return Ok(None);
        }
        let run = read_json_retry(&marker)?;
        let bad =
            || SyncError::Invalid("The interrupted sync does not name a safe backup set.".into());
        let path = Path::new(run.get("backup").and_then(Value::as_str).ok_or_else(bad)?);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| backup_name(n))
            .ok_or_else(bad)?;
        // The folder may have been carried to another computer. Never trust an
        // absolute path in a portable ledger, even for a resumed sync.
        let current = plain_child(&self.dir, &Path::new("backups").join(name))?;
        if !current.is_dir() {
            return Err(bad());
        }
        Ok(Some(current))
    }
}

fn backup_name(name: &str) -> bool {
    let Some((date, rest)) = name.split_once('-') else {
        return false;
    };
    let (time, suffix) = rest.split_once('-').unwrap_or((rest, "0"));
    date.len() == 8
        && time.len() == 6
        && !suffix.is_empty()
        && [date, time, suffix]
            .iter()
            .all(|s| s.bytes().all(|c| c.is_ascii_digit()))
}

struct RootFiles {
    metadata: Value,
    stamps: Map<String, Value>,
    meta_hash: blake3::Hash,
    stamp_hash: Option<blake3::Hash>,
}

impl RootFiles {
    fn digest(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        hash.update(self.meta_hash.as_bytes());
        if let Some(stamps) = self.stamp_hash {
            hash.update(stamps.as_bytes());
        }
        *hash.finalize().as_bytes()
    }
}

fn root_files(root: &Path) -> Result<RootFiles> {
    let read = |name: &str| -> Result<(Value, blake3::Hash)> {
        let path = plain_child(root, Path::new(name))?;
        let bytes = std::fs::read(&path)?;
        let data = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let value = serde_json::from_slice(data)
            .map_err(|e| SyncError::Invalid(format!("Cannot read {name}: {e}")))?;
        Ok((value, blake3::hash(&bytes)))
    };
    let (metadata, meta_hash) = read("metadata.json")?;
    let (stamps, stamp_hash) = if plain_child(root, Path::new("mtime.json"))?.try_exists()? {
        let (Value::Object(stamps), hash) = read("mtime.json")? else {
            return Err(SyncError::Invalid("mtime.json is not an object.".into()));
        };
        if stamps
            .values()
            .any(|v| v.as_i64().is_none_or(|n| n < 0 || n == i64::MAX))
        {
            return Err(SyncError::Invalid(
                "mtime.json contains an invalid count or timestamp.".into(),
            ));
        }
        (stamps, Some(hash))
    } else {
        (Map::new(), None)
    };
    Ok(RootFiles {
        metadata,
        stamps,
        meta_hash,
        stamp_hash,
    })
}

/// Eagle can omit old items from the timestamp map. Only fall back to a
/// directory listing when publishing an index that has no total of its own.
fn count_item_directories(
    root: &Path,
    progress: &mut dyn FnMut(&Progress),
    cancel: &AtomicBool,
) -> Result<Option<i64>> {
    let mut count = 0usize;
    let phase = "Counting library items";
    progress(&Progress {
        phase,
        done: 0,
        total: 0,
    });
    for entry in std::fs::read_dir(plain_child(root, Path::new("images"))?)? {
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_suffix(".info"))
                .is_some_and(is_plain_id)
        {
            count += 1;
            if count.is_multiple_of(4096) {
                progress(&Progress {
                    phase,
                    done: count,
                    total: 0,
                });
            }
        }
    }
    Ok((!cancel.load(Ordering::Acquire)).then_some(count as i64))
}

/// A cloud synchronizer or another app may have replaced a root file while
/// comparing items. Validate again just before publishing the replacement.
fn check_unchanged(path: &Path, expected: Option<blake3::Hash>) -> Result<()> {
    require_plain(path)?;
    let current = match std::fs::File::open(path) {
        Ok(mut file) => Some(blake3::Hasher::new().update_reader(&mut file)?.finalize()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if current != expected {
        return Err(SyncError::Invalid(format!(
            "{} changed while syncing. Preview the sync again.",
            path.display()
        )));
    }
    Ok(())
}

struct WriteGate<'a> {
    root: &'a Path,
    options: GateOptions,
    last: std::time::Instant,
    db_version: i64,
}

impl WriteGate<'_> {
    fn check(&mut self, db: &rusqlite::Connection, force: bool) -> Result<()> {
        if !force && self.last.elapsed() < std::time::Duration::from_secs(10) {
            return Ok(());
        }
        if let Some(reason) = eagle_in_use(self.root, &self.options) {
            return Err(SyncError::EagleRunning(reason));
        }
        self.check_db(db)?;
        self.last = std::time::Instant::now();
        Ok(())
    }

    fn check_db(&self, db: &rusqlite::Connection) -> Result<()> {
        if self.db_version != db.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))? {
            return Err(SyncError::Invalid(
                "Another process edited Suzaku during sync. Preview the remaining changes again."
                    .into(),
            ));
        }
        Ok(())
    }

    /// Take the writer slot before checking the version. No other connection
    /// can commit between this check and the progress updates.
    fn begin_write<'c>(&self, db: &'c rusqlite::Connection) -> Result<rusqlite::Transaction<'c>> {
        let tx =
            rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
        self.check_db(&tx)?;
        Ok(tx)
    }
}

fn enumerate_uploads(data_dir: &Path) -> Result<Vec<String>> {
    let dir = plain_child(data_dir, Path::new("uploads"))?;
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_suffix(".info"))
            .filter(|id| is_plain_id(id))
        {
            require_plain(&entry.path())?;
            if entry.file_type()?.is_dir() {
                ids.push(id.to_string());
            }
        }
    }
    Ok(ids)
}

fn file_stem(path: &Path) -> &str {
    path.file_stem().and_then(|s| s.to_str()).unwrap_or("")
}

fn file_ext(path: &Path) -> &str {
    path.extension().and_then(|s| s.to_str()).unwrap_or("")
}

/// An original can itself be named "shot_thumbnail.png". After a rename,
/// only accept one unambiguous original with the expected extension.
fn upload_files(data_dir: &Path, item: &DbItem) -> Result<(PathBuf, Option<PathBuf>)> {
    let info = plain_child(
        data_dir,
        &Path::new("uploads").join(format!("{}.info", item.eagle_id)),
    )?;
    let expected = payload_name(&synced_stem(&item.name, &item.ext), &item.ext)?;
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&info)? {
        let entry = entry?;
        let path = entry.path();
        require_plain(&path)?;
        if entry.file_type()?.is_file()
            && !entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case("metadata.json")
        {
            files.push(path);
        }
    }
    let candidates: Vec<_> = files
        .iter()
        .filter(|p| {
            if !file_ext(p).eq_ignore_ascii_case(&item.ext) {
                return false;
            }
            let stem = file_stem(p);
            !stem.ends_with("_thumbnail")
                || p.file_name() == Some(expected.as_ref())
                || files
                    .iter()
                    .any(|other| file_stem(other) == format!("{stem}_thumbnail"))
        })
        .collect();
    let [payload] = candidates.as_slice() else {
        return Err(SyncError::Invalid(
            "The original in Suzaku's uploads is missing or ambiguous.".into(),
        ));
    };
    if item.size > 0 && payload.metadata()?.len() != item.size as u64 {
        return Err(SyncError::Invalid(
            "The original's size changed. Check the uploaded file.".into(),
        ));
    }
    let sidecar = format!("{}_thumbnail", file_stem(payload));
    let thumb = files
        .iter()
        .find(|p| *p != *payload && (file_stem(p) == sidecar || file_stem(p) == "_thumbnail"));
    Ok(((*payload).clone(), thumb.cloned()))
}

/// Companion `<stem>.funscript` and `<stem>.<axis>.funscript` sidecars stored next to an uploaded
/// original in `uploads/<eagle_id>.info/`.
fn upload_funscripts(
    data_dir: &Path,
    item: &DbItem,
    payload: &Path,
) -> Result<Vec<(PathBuf, Option<String>)>> {
    if item.ext.eq_ignore_ascii_case("funscript") {
        return Ok(Vec::new());
    }
    let info = plain_child(
        data_dir,
        &Path::new("uploads").join(format!("{}.info", item.eagle_id)),
    )?;
    let payload_stem = file_stem(payload);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&info)? {
        let entry = entry?;
        let path = entry.path();
        require_plain(&path)?;
        if !entry.file_type()?.is_file() || !file_ext(&path).eq_ignore_ascii_case("funscript") {
            continue;
        }
        let stem = file_stem(&path);
        if stem == payload_stem {
            out.push((path, None));
        } else if let Some(axis) = stem
            .strip_prefix(payload_stem)
            .and_then(|rest| rest.strip_prefix('.'))
            .filter(|a| !a.is_empty() && !a.contains('.'))
            .map(str::to_string)
        {
            out.push((path, Some(axis)));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[allow(clippy::too_many_lines)]
fn run(
    mode: Mode,
    db: &Path,
    root: &Path,
    opts: &SyncOptions,
    progress: &mut dyn FnMut(&Progress),
    cancel: &AtomicBool,
) -> Result<(SyncPlan, SyncReport)> {
    if cancel.load(Ordering::Acquire) {
        return Ok((
            SyncPlan::default(),
            SyncReport {
                cancelled: true,
                ..SyncReport::default()
            },
        ));
    }
    let _lease = phoenix_db::writer::shared_lease(db)?;
    let now = opts.now_ms.unwrap_or_else(now_ms);
    let mut review = review::Check::start(mode, opts, now);
    let mut plan = SyncPlan {
        eagle_in_use: eagle_in_use(root, &opts.gate),
        overwrite_conflicts: opts.allow_eagle_newer && opts.overwrite_conflicts,
        ..SyncPlan::default()
    };
    if mode == Mode::Apply
        && let Some(reason) = &plan.eagle_in_use
    {
        return Err(SyncError::EagleRunning(reason.clone()));
    }
    let metadata_path = plain_child(root, Path::new("metadata.json"))?;
    plain_child(root, Path::new("images"))?;
    for child in ["eagle-sync/backups", "eagle-sync/state.json", "uploads"] {
        plain_child(&opts.data_dir, Path::new(child))?;
    }
    let ledger = Ledger::new(&opts.data_dir);
    let _sync_lock = if mode == Mode::Apply {
        Some(ledger.lock()?)
    } else {
        None
    };
    let resumed_dir = ledger.resumed_dir()?;
    plan.resume_pending = resumed_dir.is_some();
    if !metadata_path.is_file() || !root.join("images").is_dir() {
        return Err(SyncError::Invalid(format!(
            "not an Eagle library (needs metadata.json and images/): {}",
            root.display()
        )));
    }
    let conn = open_db(db, mode)?;
    if let Some(bound) = meta_value(&conn, "library_root")?
        && Path::new(&bound).canonicalize()? != root.canonicalize()?
    {
        return Err(SyncError::Invalid(
            "The database belongs to a different library.".into(),
        ));
    }
    let mut report = SyncReport::default();

    // Changes Eagle holds that Suzaku has not read.
    progress(&Progress {
        phase: "Checking Eagle for changes",
        done: 0,
        total: 0,
    });
    let mut gate = WriteGate {
        root,
        options: GateOptions {
            recent_write: std::time::Duration::ZERO,
            ..opts.gate.clone()
        },
        last: std::time::Instant::now(),
        db_version: conn.query_row("PRAGMA data_version", [], |r| r.get(0))?,
    };
    let files = root_files(root)?;
    let digest = files.digest();
    let RootFiles {
        metadata: root_raw,
        stamps: mut mtime,
        meta_hash,
        stamp_hash,
    } = files;
    plan.root_digest = digest;
    if opts
        .expected_root
        .is_some_and(|expected| digest != expected)
    {
        return Err(SyncError::Invalid(
            "The library changed after the preview. Preview the sync again.".into(),
        ));
    }
    plan.eagle_newer = eagle_newer(&conn, &mtime, cancel)?;
    if cancel.load(Ordering::Acquire) {
        report.cancelled = true;
        return Ok((plan, report));
    }
    // Root metadata and Suzaku's folders.
    let Value::Object(root_meta) = root_raw else {
        return Err(SyncError::Invalid("metadata.json is not an object".into()));
    };
    if ["folders", "tagsGroups"]
        .iter()
        .any(|key| root_meta.get(*key).is_some_and(|v| !v.is_array()))
    {
        return Err(SyncError::Invalid(
            "The folder or tag group list is unreadable.".into(),
        ));
    }
    let folders = load_folders(&conn)?;
    let mut taken_folder_ids: HashSet<String> =
        folders.iter().filter_map(|f| f.eagle_id.clone()).collect();
    let mut index = HashMap::new();
    index_existing(
        root_meta
            .get("folders")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice),
        &mut index,
    )?;
    taken_folder_ids.extend(index.keys().map(|id| (*id).to_owned()));
    let previous_root = meta_value(&conn, crate::root_meta::ROOT_DIGEST_KEY)?;
    let external_root = match &previous_root {
        Some(known) => known != meta_hash.to_hex().as_str(),
        // An older database has no digest. Detect timestamped changes until
        // the first successful incoming pass establishes a baseline.
        None => folders.iter().any(|f| {
            f.eagle_id
                .as_deref()
                .and_then(|id| index.get(id))
                .and_then(|node| node.get("modificationTime"))
                .and_then(Value::as_i64)
                .is_some_and(|stamp| stamp > f.modified)
        }),
    };
    let mut eagle_ids: HashMap<i64, String> = HashMap::new();
    let mut fresh_ids: Vec<(i64, String)> = Vec::new();
    for f in &folders {
        match &f.eagle_id {
            Some(id) => {
                eagle_ids.insert(f.id, id.clone());
            }
            None => {
                let id = review.allocate(&taken_folder_ids)?;
                taken_folder_ids.insert(id.clone());
                eagle_ids.insert(f.id, id.clone());
                fresh_ids.push((f.id, id));
            }
        }
    }
    let root_build = build_root(
        &conn,
        &root_meta,
        &folders,
        &eagle_ids,
        index,
        fresh_ids.len(),
        &mut review,
    )?;
    plan.new_folders = root_build.new_folders;
    plan.folders_changed = root_build.folders_changed;
    plan.tag_groups_changed = root_build.tag_groups_changed;
    if external_root && (plan.folders_changed || plan.tag_groups_changed) {
        plan.eagle_newer.get_or_insert_default().root_changed = true;
    }
    let deletions::Selection {
        ready: deletions,
        deferred,
    } = deletions::preflight(
        &conn,
        root,
        opts,
        &mtime,
        resumed_dir.as_deref(),
        &mut plan,
        cancel,
    )?;
    report.conflicts = plan.conflicts.len();
    if cancel.load(Ordering::Acquire) {
        report.cancelled = true;
        return Ok((plan, report));
    }
    review.root(
        opts,
        digest,
        &root_build,
        &deletions,
        resumed_dir.as_deref(),
    )?;
    if mode == Mode::Apply
        && !opts.allow_eagle_newer
        && let Some(newer) = &plan.eagle_newer
    {
        return Err(SyncError::EagleNewer(format!(
            "{} Import the changes first or review the sync before proceeding.",
            newer.summary()
        )));
    }

    let interrupted = uploads::interrupted(&conn, resumed_dir.as_deref())?;
    // Backup set (apply only), continuing an interrupted run's.
    let backup = if mode == Mode::Apply {
        std::fs::create_dir_all(&ledger.dir)?;
        let run_file = ledger.dir.join("run.json");
        report.resumed = resumed_dir.is_some();
        if cancel.load(Ordering::Acquire) {
            report.cancelled = true;
            return Ok((plan, report));
        }
        gate.check(&conn, false)?;
        gate.check_db(&conn)?;
        phoenix_db::sync_tracking::seed_dirty_from_history(&conn)?;
        if opts.full {
            phoenix_db::sync_tracking::mark_all(&conn)?;
        }
        let dir = resumed_dir.clone().unwrap_or_else(|| {
            let base = ledger.dir.join("backups").join(civil_stamp(now));
            let mut dir = base.clone();
            let mut n = 1;
            while dir.exists() || dir.is_symlink() {
                dir = PathBuf::from(format!("{}-{n}", base.display()));
                n += 1;
            }
            dir
        });
        require_plain(&dir)?;
        std::fs::create_dir_all(&dir)?;
        write_atomic(
            &run_file,
            &json_bytes(
                &json!({ "started_ms": now, "backup": dir.file_name().and_then(|s| s.to_str()) }),
            )?,
        )?;
        report.backup_dir = Some(dir.clone());
        Some(BackupSet { dir })
    } else {
        None
    };
    let mut pending = BTreeMap::<String, (i64, bool)>::new();
    if mode == Mode::Apply {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS eagle_sync_pending (
                eagle_id TEXT PRIMARY KEY, stamp INTEGER NOT NULL, is_new INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS eagle_sync_publishing (
                eagle_id TEXT PRIMARY KEY, item_id INTEGER NOT NULL,
                backup TEXT NOT NULL, metadata_digest BLOB NOT NULL
             ) WITHOUT ROWID;",
        )?;
    }

    // Folders and tag groups first, so the items' folder ids resolve.
    if mode == Mode::Apply && (plan.folders_changed || plan.tag_groups_changed) {
        if !fresh_ids.is_empty() {
            let tx = gate.begin_write(&conn)?;
            for (id, eagle) in &fresh_ids {
                tx.execute(
                    "UPDATE folders SET eagle_id = ?1 WHERE id = ?2 AND eagle_id IS NULL",
                    rusqlite::params![eagle, id],
                )?;
            }
            tx.commit()?;
        }
        let backup = backup.as_ref().expect("backup in apply mode");
        backup.save(root, Path::new("metadata.json"))?;
        let mut new_root = root_meta;
        new_root.insert("folders".into(), root_build.folders);
        new_root.insert("tagsGroups".into(), root_build.tags_groups);
        new_root.insert("modificationTime".into(), json!(now));
        if !new_root.contains_key("applicationVersion") {
            new_root.insert("applicationVersion".into(), json!("4.0.0"));
        }
        for key in ["smartFolders", "quickAccess"] {
            new_root.entry(key).or_insert_with(|| json!([]));
        }
        let bytes = json_bytes(&Value::Object(new_root))?;
        gate.check(&conn, true)?;
        check_unchanged(&metadata_path, Some(meta_hash))?;
        write_atomic(&metadata_path, &bytes)?;
        crate::root_meta::remember_root(&conn, blake3::hash(&bytes))?;
        report.folders_written = plan.folders_changed;
        report.tag_groups_written = plan.tag_groups_changed;
    }

    // Items.
    let known_tags: HashSet<String> = conn
        .prepare("SELECT name FROM tags")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let known_folders: HashSet<String> = eagle_ids.values().cloned().collect();
    // Planning is read-only, including the very first preview and full scans.
    let mut candidates = Vec::new();
    if opts.full {
        candidates.push("SELECT id AS item_id FROM items");
    } else {
        if conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='eagle_dirty')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            candidates.push("SELECT item_id FROM eagle_dirty");
        }
        if meta_value(&conn, phoenix_db::sync_tracking::SEEDED_KEY)?.is_none() {
            // 31: name, rating, note, URL, trash; 64: comments.
            candidates.push("SELECT id AS item_id FROM items WHERE suzaku_edited & 95 != 0");
            candidates.push(
                "SELECT item_id FROM item_tags WHERE suggested = 0 AND source != 'eagle-import'",
            );
        }
    }
    let mut candidate_ids: Vec<i64> = if candidates.is_empty() {
        Vec::new()
    } else {
        conn.prepare(&(candidates.join(" UNION ") + " ORDER BY item_id"))?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    let upload_ids = enumerate_uploads(&opts.data_dir)?;
    {
        // An upload or interrupted publication is a candidate when Suzaku knows the item and
        // either has never published it (no `eagle_extra_json`) or must inspect it again.
        let mut by_eagle = conn.prepare_cached(
            "SELECT eagle_id, id, eagle_extra_json IS NULL FROM items
              WHERE eagle_id IN (SELECT value FROM json_each(?1))",
        )?;
        let mut have: HashSet<i64> = candidate_ids.iter().copied().collect();
        let wanted: Vec<&String> = upload_ids.iter().chain(interrupted.keys()).collect();
        for chunk in wanted.chunks(500) {
            let mut known: HashMap<String, (i64, bool)> = HashMap::with_capacity(chunk.len());
            for row in by_eagle.query_map([json_ids(chunk)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            })? {
                let (eid, id, unpublished) = row?;
                known.insert(eid, (id, unpublished));
            }
            for eid in chunk {
                let Some(&(id, unpublished)) = known.get(eid.as_str()) else {
                    continue;
                };
                let inspect = || {
                    interrupted.contains_key(*eid)
                        || !root.join("images").join(format!("{eid}.info")).is_dir()
                };
                if (unpublished || inspect()) && have.insert(id) {
                    candidate_ids.push(id);
                }
            }
        }
    }
    // Directory enumeration and receipt maps have no guaranteed order.
    if !candidate_ids.is_sorted() {
        candidate_ids.sort_unstable();
    }
    let uploads: HashSet<&String> = upload_ids.iter().collect();
    let total = candidate_ids.len();
    let loaded_at = now_ms();
    let mut done = 0usize;
    'chunks: for chunk in candidate_ids.chunks(400) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let items = load_items(&conn, chunk, &eagle_ids)?;
        if mode == Mode::Apply {
            gate.check_db(&conn)?;
        }
        let present: HashSet<i64> = items.iter().map(|i| i.id).collect();
        let mut cleared: Vec<i64> = chunk
            .iter()
            .copied()
            .filter(|id| !present.contains(id))
            .collect();
        // Cleared without Eagle holding the item: their relation edits are not in Eagle.
        let mut unwritten = cleared.clone();
        let mut extra_updates: Vec<(i64, String)> = Vec::new();
        for item in &items {
            if cancel.load(Ordering::Relaxed) {
                report.cancelled = true;
                // Commit what is done, then stop.
                if mode == Mode::Apply {
                    write_db_progress(
                        &conn,
                        &gate,
                        (&cleared, &unwritten),
                        &extra_updates,
                        loaded_at,
                        &mut pending,
                    )?;
                }
                break 'chunks;
            }
            if mode == Mode::Apply {
                gate.check(&conn, false)?;
            }
            done += 1;
            plan.checked_items += 1;
            let planned = |fields: Vec<String>| PlannedItem {
                item_id: item.id,
                eagle_id: item.eagle_id.clone(),
                name: item.name.clone(),
                fields,
            };
            if !is_plain_id(&item.eagle_id) || !safe_extension(&item.ext) {
                plan.unreadable.push((
                    item.eagle_id.clone(),
                    "the item id is not a safe folder name".into(),
                ));
                continue;
            }
            let info = plain_child(
                root,
                &Path::new("images").join(format!("{}.info", item.eagle_id)),
            )?;
            if !info.is_dir() {
                if uploads.contains(&item.eagle_id) {
                    let source = match uploads::Source::inspect(&opts.data_dir, item) {
                        Ok(source) => source,
                        Err(e) => {
                            plan.unreadable.push((item.eagle_id.clone(), e.to_string()));
                            continue;
                        }
                    };
                    review.item(item, ("new", &source))?;
                    plan.new_items.push(planned(vec!["new".into()]));
                    if let Some(backup) = &backup {
                        let result = match uploads::stage(root, &source, item, now) {
                            Ok(staged) => {
                                if cancel.load(Ordering::Acquire) {
                                    report.cancelled = true;
                                    break;
                                }
                                gate.check(&conn, false)?;
                                gate.check_db(&conn)?;
                                uploads::publish(&conn, staged, item, backup)
                            }
                            Err(e) => Err(e),
                        };
                        match result {
                            Ok(()) => {
                                pending.insert(item.eagle_id.clone(), (now, true));
                                report.new_items += 1;
                                extra_updates
                                    .push((item.id, extra_with(item, now, Some(item.created))));
                                cleared.push(item.id);
                            }
                            Err(e) => {
                                plan.new_items.discard_last();
                                report.skipped.push((item.eagle_id.clone(), e.to_string()));
                            }
                        }
                    }
                } else {
                    plan.missing_in_eagle += 1;
                    cleared.push(item.id);
                    unwritten.push(item.id);
                }
                progress(&Progress {
                    phase: "Comparing items",
                    done,
                    total,
                });
                continue;
            }
            let meta_path = info.join("metadata.json");
            let (meta, meta_digest) = match read_json_with_digest(&meta_path) {
                Ok((Value::Object(m), digest)) => (m, digest),
                Ok(_) => {
                    plan.unreadable.push((
                        item.eagle_id.clone(),
                        "metadata.json is not an object".into(),
                    ));
                    continue;
                }
                Err(e) => {
                    plan.unreadable.push((item.eagle_id.clone(), e.to_string()));
                    continue;
                }
            };
            if meta.get("id").and_then(Value::as_str) != Some(item.eagle_id.as_str()) {
                plan.unreadable.push((
                    item.eagle_id.clone(),
                    "Metadata belongs to another item.".into(),
                ));
                continue;
            }
            let stored_lm = item
                .extra
                .as_ref()
                .and_then(|m| m.get("lastModified"))
                .and_then(Value::as_i64);
            let file_lm = meta.get("lastModified").and_then(Value::as_i64);
            let index_lm = mtime.get(&item.eagle_id).and_then(Value::as_i64);
            let (changes, rename) = diff_existing(&meta, item, &known_tags, &known_folders);
            if let Some(field) = unsupported_field(&meta, &changes) {
                plan.unreadable.push((
                    item.eagle_id.clone(),
                    format!("Unrecognized {field} in metadata.json."),
                ));
                continue;
            }
            let rename = if let Some((old, new)) = &rename {
                let ext = str_of(&meta, "ext");
                if !ext.eq_ignore_ascii_case(&item.ext) {
                    plan.unreadable.push((
                        item.eagle_id.clone(),
                        "The original's extension changed.".into(),
                    ));
                    continue;
                }
                match renames::Plan::inspect(
                    &info,
                    old,
                    new,
                    ext,
                    meta_digest,
                    resumed_dir.as_deref(),
                    &item.eagle_id,
                ) {
                    Ok(moves) => Some(moves),
                    Err(e) => {
                        plan.unreadable.push((item.eagle_id.clone(), e.to_string()));
                        continue;
                    }
                }
            } else {
                None
            };
            // A directory can appear before the chunk transaction commits.
            // An ID or matching editable fields alone never identify an upload.
            let proof = interrupted.get(&item.eagle_id);
            let upload =
                proof.is_some() || (uploads.contains(&item.eagle_id) && stored_lm.is_none());
            if upload {
                let verified = file_lm.filter(|lm| {
                    stored_lm.is_none_or(|s| s == *lm)
                        && index_lm.is_none_or(|s| s <= *lm)
                        && proof.is_some_and(|receipt| {
                            receipt
                                .matches(
                                    &opts.data_dir,
                                    &info,
                                    item,
                                    str_of(&meta, "name"),
                                    meta_digest,
                                )
                                .unwrap_or(false)
                        })
                });
                let Some(lm) = verified else {
                    plan.conflicts.push(planned(vec![
                        "Cannot verify the original for this upload ID.".into(),
                    ]));
                    report.conflicts += 1;
                    continue;
                };
                let mut fields = vec!["resume upload".into()];
                fields.extend(changes.iter().map(|(key, _)| (*key).to_string()));
                review.item(item, ("resume", meta_digest.as_bytes(), &changes, &rename))?;
                plan.new_items.push(planned(fields));
                if mode == Mode::Apply {
                    report.new_items += 1;
                    let extra = (item.id, extra_with(item, lm, Some(item.created)));
                    if changes.is_empty() {
                        pending.insert(item.eagle_id.clone(), (lm, true));
                        extra_updates.push(extra);
                        cleared.push(item.id);
                    } else {
                        // Preserve proof of the first publication before editing
                        // its files. A second crash then resumes an ordinary edit.
                        let mut receipt = BTreeMap::from([(item.eagle_id.clone(), (lm, true))]);
                        write_db_progress(
                            &conn,
                            &gate,
                            (&[], &[]),
                            &[extra],
                            loaded_at,
                            &mut receipt,
                        )?;
                    }
                }
                if changes.is_empty() {
                    progress(&Progress {
                        phase: "Comparing items",
                        done,
                        total,
                    });
                    continue;
                }
            }
            // An edit to an existing item has a pre-write backup instead.
            if let (Some(dir), Some(lm)) = (&resumed_dir, file_lm)
                && changes.is_empty()
                && plain_child(
                    dir,
                    &Path::new("library/images")
                        .join(format!("{}.info/metadata.json", item.eagle_id)),
                )?
                .is_file()
            {
                review.item(item, ("resume-edit", meta_digest.as_bytes()))?;
                if mode == Mode::Apply {
                    pending.insert(item.eagle_id.clone(), (lm, false));
                    extra_updates.push((item.id, extra_with(item, lm, None)));
                    cleared.push(item.id);
                }
                continue;
            }
            if !upload && (file_lm != stored_lm || index_lm > stored_lm) {
                let verified = stored_lm.is_some() && file_lm.is_some();
                if verified && !changes.is_empty() {
                    plan.conflicting_edits.push(planned(
                        changes.iter().map(|(k, _)| (*k).to_string()).collect(),
                    ));
                }
                if !verified || !plan.overwrite_conflicts || changes.is_empty() {
                    plan.conflicts.push(planned(vec![
                        "changed in Eagle since Suzaku read it".into(),
                    ]));
                    report.conflicts += 1;
                    continue;
                }
            }
            if changes.is_empty() {
                cleared.push(item.id);
            } else {
                if !upload {
                    review.item(item, ("edit", meta_digest.as_bytes(), &changes, &rename))?;
                    plan.changed_items.push(planned(
                        changes.iter().map(|(k, _)| (*k).to_string()).collect(),
                    ));
                }
                if let Some(backup) = &backup {
                    let latest = file_lm.max(index_lm).max(stored_lm);
                    match write_existing_item(
                        root,
                        &info,
                        &meta,
                        &changes,
                        rename.as_ref(),
                        item,
                        backup,
                        now,
                        latest,
                    ) {
                        Ok(lm) => {
                            pending.insert(item.eagle_id.clone(), (lm, false));
                            if !upload {
                                report.changed_items += 1;
                            }
                            extra_updates.push((
                                item.id,
                                extra_with(item, lm, upload.then_some(item.created)),
                            ));
                            cleared.push(item.id);
                        }
                        Err(e) => {
                            if !upload {
                                plan.changed_items.discard_last();
                            }
                            report.skipped.push((item.eagle_id.clone(), e.to_string()));
                        }
                    }
                }
            }
            if done.is_multiple_of(50) || total < 100 {
                progress(&Progress {
                    phase: "Comparing items",
                    done,
                    total,
                });
            }
        }
        if !report.cancelled
            && let Some(last) = chunk.last()
        {
            review.through(*last)?;
        }
        if mode == Mode::Apply {
            write_db_progress(
                &conn,
                &gate,
                (&cleared, &unwritten),
                &extra_updates,
                loaded_at,
                &mut pending,
            )?;
        }
        progress(&Progress {
            phase: "Comparing items",
            done,
            total,
        });
    }

    report.cancelled |= cancel.load(Ordering::Acquire);
    if !report.cancelled {
        review.through(i64::MAX)?;
        plan.confirmation = review.result;
    }
    if let Some(backup) = &backup
        && !report.cancelled
    {
        gate.check_db(&conn)?;
        if !deletions.is_empty() {
            // The index may have changed since preflight, even if the
            // individual metadata files are still unchanged.
            check_unchanged(&root.join("mtime.json"), stamp_hash)?;
        }
        for deletion in deletions {
            if cancel.load(Ordering::Acquire) {
                report.cancelled = true;
                break;
            }
            gate.check(&conn, false)?;
            let stamp = deletion.publish(root, backup, now)?;
            if !deletion.already_deleted {
                report.deleted_items += 1;
            }
            pending.insert(deletion.id, (stamp, false));
        }
    }

    report.skipped.total += plan.unreadable.len();
    report.skipped.examples.extend(
        plan.unreadable
            .examples
            .iter()
            .take(200 - report.skipped.examples.len())
            .cloned(),
    );
    if mode == Mode::Apply {
        let backup = backup.as_ref().expect("backup in apply mode");
        write_db_progress(&conn, &gate, (&[], &[]), &[], loaded_at, &mut pending)?;
        if !report.cancelled {
            let mut count = mtime.get("all").and_then(Value::as_i64);
            let mut changed = false;
            let mut saved =
                conn.prepare("SELECT eagle_id, stamp, is_new FROM eagle_sync_pending")?;
            let mut rows = saved.query([])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let stamp: i64 = row.get(1)?;
                let new: bool = row.get(2)?;
                if new
                    && !mtime.contains_key(&id)
                    && let Some(n) = &mut count
                {
                    *n = n.checked_add(1).filter(|n| *n < i64::MAX).ok_or_else(|| {
                        SyncError::Invalid("Invalid item count in mtime.json".into())
                    })?;
                }
                if mtime
                    .get(&id)
                    .and_then(Value::as_i64)
                    .is_none_or(|old| old < stamp)
                {
                    mtime.insert(id, json!(stamp));
                    changed = true;
                }
            }
            drop(rows);
            drop(saved);
            if changed {
                if count.is_none() {
                    count = count_item_directories(root, progress, cancel)?;
                }
                let Some(count) = count else {
                    report.cancelled = true;
                    return Ok((plan, report));
                };
                let path = root.join("mtime.json");
                if stamp_hash.is_some() {
                    backup.save(root, Path::new("mtime.json"))?;
                }
                mtime.insert("all".into(), json!(count));
                let bytes = json_bytes(&Value::Object(mtime))?;
                gate.check(&conn, true)?;
                check_unchanged(&path, stamp_hash)?;
                write_atomic(&path, &bytes)?;
            }
            gate.check_db(&conn)?;
            let tags_path = plain_child(root, Path::new("tags.json"))?;
            if !tags_path.is_file() {
                gate.check(&conn, true)?;
                write_atomic(
                    &tags_path,
                    &json_bytes(&json!({ "historyTags": [], "starredTags": [] }))?,
                )?;
            }
            let state = json!({
                "last_sync_ms": now,
                "new_items": report.new_items,
                "changed_items": report.changed_items,
                "deleted_items": report.deleted_items,
                "backup": backup.dir,
            });
            // Retain skipped deletions before advancing the last-sync time.
            // A retry must still find them even after an unrelated success.
            let tx = gate.begin_write(&conn)?;
            deletions::save_deferred(&tx, &deferred)?;
            tx.commit()?;
            write_atomic(&ledger.dir.join("state.json"), &json_bytes(&state)?)?;
            let tx = gate.begin_write(&conn)?;
            tx.execute("DELETE FROM eagle_sync_pending", [])?;
            tx.execute("DELETE FROM eagle_sync_publishing", [])?;
            tx.execute(
                "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![
                    phoenix_db::maintenance::EAGLE_SYNC_BACK_WATERMARK_KEY,
                    now.to_string(),
                ],
            )?;
            tx.commit()?;
            std::fs::remove_file(ledger.dir.join("run.json"))?;
        }
    }
    Ok((plan, report))
}

fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && id != "all"
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The `eagle_extra_json` after a write: what Suzaku now knows Eagle holds for the item.
fn extra_with(item: &DbItem, last_modified: i64, modification_time: Option<i64>) -> String {
    let mut extra = item.extra.clone().unwrap_or_default();
    extra.insert("lastModified".into(), json!(last_modified));
    if let Some(m) = modification_time {
        extra.entry("modificationTime").or_insert(json!(m));
    }
    Value::Object(extra).to_string()
}

fn write_db_progress(
    conn: &rusqlite::Connection,
    gate: &WriteGate<'_>,
    (cleared, unwritten): (&[i64], &[i64]),
    extras: &[(i64, String)],
    loaded_at: i64,
    pending: &mut BTreeMap<String, (i64, bool)>,
) -> Result<()> {
    if cleared.is_empty() && extras.is_empty() && pending.is_empty() {
        return Ok(());
    }
    let tx = gate.begin_write(conn)?;
    // One statement per kind of row, each fed the whole batch as a JSON array.
    if !pending.is_empty() {
        let rows: Vec<(&String, i64, bool)> = pending
            .iter()
            .map(|(id, (stamp, new))| (id, *stamp, *new))
            .collect();
        tx.prepare_cached(
            "INSERT INTO eagle_sync_pending
             SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'), json_extract(value, '$[2]')
               FROM json_each(?1) WHERE true
             ON CONFLICT(eagle_id) DO UPDATE SET stamp=max(stamp,excluded.stamp), is_new=max(is_new,excluded.is_new)",
        )?
        .execute([json_ids(&rows)])?;
        let published: Vec<&String> = rows.iter().filter(|r| r.2).map(|r| r.0).collect();
        if !published.is_empty() {
            tx.prepare_cached(
                "DELETE FROM eagle_sync_publishing WHERE eagle_id IN (SELECT value FROM json_each(?1))",
            )?
            .execute([json_ids(&published)])?;
        }
    }
    if !extras.is_empty() {
        // The last update of an item wins, as when they ran one by one.
        let mut latest: HashMap<i64, &String> = HashMap::with_capacity(extras.len());
        for (id, extra) in extras {
            latest.insert(*id, extra);
        }
        let rows: Vec<(i64, &String)> = latest.into_iter().collect();
        tx.prepare_cached(
            "UPDATE items SET eagle_extra_json = u.extra
               FROM (SELECT json_extract(value, '$[0]') AS id, json_extract(value, '$[1]') AS extra
                       FROM json_each(?1)) AS u
              WHERE items.id = u.id",
        )?
        .execute([json_ids(&rows)])?;
    }
    if !cleared.is_empty() {
        tx.prepare_cached(
            "DELETE FROM eagle_dirty
              WHERE item_id IN (SELECT value FROM json_each(?1)) AND at_ms < ?2",
        )?
        .execute(rusqlite::params![json_ids(cleared), loaded_at])?;
        // The comment changes made before the read are in Eagle now.
        phoenix_db::comments::clear_synced(&tx, cleared, loaded_at)?;
        // So are pending tag and folder edits of items Eagle now holds as Suzaku does.
        let unwritten: HashSet<i64> = unwritten.iter().copied().collect();
        let synced: Vec<i64> = cleared
            .iter()
            .copied()
            .filter(|id| !unwritten.contains(id))
            .collect();
        phoenix_db::sync_tracking::clear_synced_relations(&tx, &synced)?;
    }
    tx.commit()?;
    pending.clear();
    Ok(())
}

fn next_stamp(previous: i64, now: i64) -> Result<i64> {
    let stamp = now.max(previous.saturating_add(1));
    if !(0..i64::MAX).contains(&stamp) {
        return Err(SyncError::Invalid("Invalid item timestamp.".into()));
    }
    Ok(stamp)
}

#[allow(clippy::too_many_arguments)]
fn write_existing_item(
    root: &Path,
    info: &Path,
    meta: &Map<String, Value>,
    changes: &[Change],
    rename: Option<&renames::Plan>,
    item: &DbItem,
    backup: &BackupSet,
    now: i64,
    latest: Option<i64>,
) -> Result<i64> {
    let rel = PathBuf::from("images")
        .join(format!("{}.info", item.eagle_id))
        .join("metadata.json");
    backup.save(root, &rel)?;
    let lm = next_stamp(latest.unwrap_or(0), now)?;
    let mut next = meta.clone();
    for (key, value) in changes {
        match value {
            Some(v) => next.insert((*key).to_string(), v.clone()),
            None => next.remove(*key),
        };
    }
    next.insert("lastModified".into(), json!(lm));
    let bytes = json_bytes(&Value::Object(next))?;
    let metadata = info.join("metadata.json");
    if read_json_retry(&metadata)?.as_object() != Some(meta) {
        return Err(SyncError::Invalid("The item changed while syncing.".into()));
    }
    if let Some(plan) = rename {
        plan.execute(info, backup, &item.eagle_id)?;
    }
    if let Err(e) = files::replace_file(&metadata, &bytes) {
        if let Some(plan) = rename {
            plan.rollback(info)?;
        }
        return Err(e);
    }
    // The metadata has already changed. Never undo only the file moves
    // if flushing the directory fails after the replacement.
    phoenix_db::layout::sync_directory(info)?;
    Ok(lm)
}

const NEWER_CAP: usize = 100_000;

/// Counts what Eagle holds that Suzaku has not read: `mtime.json` entries above Suzaku's watermark
/// whose value is not the `lastModified` Suzaku has stored (or whose item Suzaku has never seen).
fn eagle_newer(
    conn: &rusqlite::Connection,
    obj: &Map<String, Value>,
    cancel: &AtomicBool,
) -> Result<Option<EagleNewer>> {
    let watermark: i64 = meta_value(conn, "eagle_sync_watermark")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut stored = conn.prepare_cached(
        "SELECT eagle_id, json_extract(eagle_extra_json, '$.lastModified') FROM items
          WHERE eagle_id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut tomb = conn.prepare_cached(
        "SELECT DISTINCT eagle_id FROM deleted_items
          WHERE eagle_id IN (SELECT value FROM json_each(?1)) AND reimportable = 0",
    )?;
    // Entries above the watermark, in `mtime.json` order, looked up 500 at a time.
    let mut above = obj.iter().filter_map(|(id, v)| {
        let lm = v.as_i64().filter(|lm| *lm > watermark)?;
        (id != "all").then_some((id, lm))
    });
    let mut count = 0usize;
    let mut capped = false;
    'chunks: loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let chunk: Vec<(&String, i64)> = above.by_ref().take(500).collect();
        if chunk.is_empty() {
            break;
        }
        let ids: Vec<&String> = chunk.iter().map(|(id, _)| *id).collect();
        let list = json_ids(&ids);
        let mut known: HashMap<String, Option<i64>> = HashMap::with_capacity(chunk.len());
        for row in stored.query_map([&list], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })? {
            let (id, lm) = row?;
            known.insert(id, lm);
        }
        let mut tombstones: HashSet<String> = HashSet::new();
        if ids.len() > known.len() {
            for row in tomb.query_map([&list], |r| r.get::<_, String>(0))? {
                tombstones.insert(row?);
            }
        }
        for (id, lm) in chunk {
            if cancel.load(Ordering::Relaxed) {
                break 'chunks;
            }
            let differs = match known.get(id.as_str()) {
                Some(Some(s)) => lm > *s,
                Some(None) => true,
                None => !tombstones.contains(id.as_str()),
            };
            if differs {
                count += 1;
                if count >= NEWER_CAP {
                    capped = true;
                    break 'chunks;
                }
            }
        }
    }
    Ok((count > 0).then_some(EagleNewer {
        items: count,
        capped,
        root_changed: false,
    }))
}

#[cfg(test)]
mod tests;
