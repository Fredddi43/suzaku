//! Where a library's data lives, shared by the desktop, `suzakud` and `suzaku-cli`.
//!
//! A library adopted from an Eagle `.library` keeps Suzaku's data in a `suzaku/` folder inside
//! it (`<library>/suzaku/`), so the whole library (originals, Eagle's files and Suzaku's data)
//! moves as one folder. Anything specific to this machine stays in the per-user directory.
//!
//! | In `<library>/suzaku/` (per library, portable) | In the per-user directory (per machine) |
//! |---|---|
//! | `library.json` (the manifest), `suzaku.db` (unless kept local, see below), `suzaku.snapshot.db` (a consistent copy of a locally kept database), `uploads/` (files imported into Suzaku, phone uploads), `staging/` (resumable transfers), `funscripts/`, `folder_covers.idx`, `thumb_paths.idx`, `exports/`, `eagle-sync/` (the sync ledger and backups) | `desktop_settings.json`, `server.json`, `rpc.token`, mobile pairing token, `suzakud.lock` / `suzakud.log`, `plugins/`, `storage.json` (the per-library database location), `cache/` (tile caches), and the database itself when it is kept local |
//!
//! **Database location.** The live SQLite database (with its WAL) is the one thing that should
//! not sit on a slow or removable disk: a 4–5 GB database on a USB hard disk is slow, and a
//! dropped drive can corrupt it. `storage.json` can therefore point a library's database at a
//! local directory; the rest still lives in `<library>/suzaku/`, and a consistent snapshot of the
//! database is written to `<library>/suzaku/suzaku.snapshot.db` so the library stays portable
//! (see [`write_snapshot`]). Default: everything in `<library>/suzaku/`, except that a library
//! found on a removable, rotational, network or unclassified drive gets a local database (see
//! [`recommends_local_database`]).
//!
//! **Resolution.** [`resolve`] is the one function: a database path in, a [`Layout`] out. A
//! database without a `library_root`, or one whose library has no manifest yet (a *legacy*
//! layout), keeps everything beside the database exactly as before. [`prepare`] additionally
//! migrates a legacy layout ([`migrate`]) and applies a pending database move.

mod backup;
mod drive;
mod handoff;
mod migrate;
mod snapshot;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use backup::{
    BACKUP_CHECK_INTERVAL, BACKUP_METADATA_VERSION, BackupCadence, BackupEntry, BackupMetadata,
    BackupOptions, BackupPrefs, BackupReason, BackupReport, DEFAULT_BACKUP_RETENTION_COUNT,
    MAX_BACKUP_RETENTION_COUNT, MIN_BACKUP_RETENTION_COUNT, RestoreReport, VerifiedBackup,
    create_backup, default_backup_dir, ensure_pre_ai_backup_for_day, library_identity,
    list_backups, parse_backup_prefs_str, read_backup_prefs, resolve_backup_dir, restore_backup,
    run_scheduled_backup_if_due, validate_backup_destination, verify_backup,
};
pub use drive::{DriveInfo, DriveKind, drive_info, recommends_local_database};
pub(crate) use handoff::pin_catalog;
pub use handoff::{SnapshotOffer, restore_snapshot, snapshot_offer};
pub use migrate::{
    MigrationReport, check_link_target, existing_library_db, inspect, link_library, new_library_db,
    prepare, prepare_with, set_pending_db_location,
};
pub(crate) use phoenix_core::now_ms;
pub use snapshot::{SNAPSHOT_CHECK_INTERVAL, SnapshotSchedule, snapshot_is_stale, write_snapshot};

/// Name of the per-library data folder inside the library.
pub use phoenix_core::atomic_fs::DATA_DIR_NAME;
/// The manifest inside the data folder; its presence marks a library as migrated.
pub const MANIFEST_FILE: &str = "library.json";
/// The database file name inside the data folder.
pub const DB_FILE: &str = "suzaku.db";
/// The consistent copy of a locally kept database.
pub const SNAPSHOT_FILE: &str = "suzaku.snapshot.db";
/// Per-user, per-machine storage choices.
pub const STORAGE_CONFIG_FILE: &str = "storage.json";
/// Suzaku Desktop's settings in the per-user directory ([`user_dir`]); the daemon reads its MCP
/// policy from here.
pub const DESKTOP_SETTINGS_FILE: &str = "desktop_settings.json";
/// Left in the old data folder after a move so a stale database path still finds the library.
pub const MOVED_FILE: &str = "library-moved.json";

/// Why a layout could not be prepared.
#[derive(Debug)]
pub enum LayoutError {
    /// Another Suzaku process holds the data (the daemon, a second migration): the message says
    /// what to stop. Retrying later works.
    Busy(String),
    /// The library folder cannot be reached (an unplugged drive) or written.
    Unreachable(String),
    /// A copy did not verify or the database did not check out; nothing was removed.
    Verify(String),
    Io(std::io::Error),
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(m) | Self::Unreachable(m) | Self::Verify(m) => f.write_str(m),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LayoutError {}

impl From<std::io::Error> for LayoutError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// `library.json` inside `<library>/suzaku/`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub version: u32,
    /// Where the data came from (`"migration"`, `"adopt"`, `"snapshot"`), for the curious.
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub created_ms: i64,
    /// A snapshot promoted on another machine starts a new line of edits.
    /// Existing version-one libraries and their databases have no marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_epoch: Option<String>,
}

/// Everything a process needs to know about where a library's files are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The live database.
    pub db_path: PathBuf,
    /// Per-library files: `uploads/`, the cover and thumbnail indexes, `exports/`, the snapshot.
    pub data_dir: PathBuf,
    /// Machine-local caches (tile cache).
    pub cache_dir: PathBuf,
    /// The adopted Eagle `.library`, when the database has one.
    pub library_root: Option<PathBuf>,
    /// `data_dir` is `<library>/suzaku/` (the library carries its own data).
    pub portable: bool,
    /// The live database sits in `data_dir` (false: kept local, a snapshot is written to `data_dir`).
    pub db_in_library: bool,
}

impl Layout {
    /// A layout with everything beside the database (the pre-`suzaku/` arrangement, and every
    /// database that has no library).
    pub fn legacy(db_path: &Path, library_root: Option<PathBuf>) -> Self {
        let dir = parent_dir(db_path);
        Self {
            db_path: db_path.to_path_buf(),
            data_dir: dir.clone(),
            cache_dir: dir,
            library_root,
            portable: false,
            db_in_library: false,
        }
    }

    /// `<data_dir>/uploads`.
    pub fn uploads_dir(&self) -> PathBuf {
        self.data_dir.join("uploads")
    }

    /// `<data_dir>/suzaku.snapshot.db`.
    pub fn snapshot_path(&self) -> PathBuf {
        self.data_dir.join(SNAPSHOT_FILE)
    }
}

fn parent_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// The per-user data directory: `%LOCALAPPDATA%\Suzaku`, `~/Library/Application Support/Suzaku`
/// or `$XDG_DATA_HOME/suzaku`. A legacy `Phoenix`/`phoenix` directory that still holds the
/// pre-rebrand `phoenix.db` or its move record wins, so it keeps its settings and tokens.
pub fn user_dir() -> Option<PathBuf> {
    let (current, legacy) = user_dir_candidates()?;
    Some(if database_known(&legacy.join("phoenix.db")) {
        legacy
    } else {
        current
    })
}

/// `(current, legacy)` per-user directories.
pub fn user_dir_candidates() -> Option<(PathBuf, PathBuf)> {
    let env_dir = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        env_dir("LOCALAPPDATA").map(|base| (base.join("Suzaku"), base.join("Phoenix")))
    } else if cfg!(target_os = "macos") {
        env_dir("HOME").map(|home| {
            let base = home.join("Library/Application Support");
            (base.join("Suzaku"), base.join("Phoenix"))
        })
    } else {
        env_dir("XDG_DATA_HOME")
            .or_else(|| env_dir("HOME").map(|home| home.join(".local/share")))
            .map(|base| (base.join("suzaku"), base.join("phoenix")))
    }
}

/// A known library still needs the recovery screen if its drive is missing or
/// the move record is unreadable. Never silently open the demo in its place.
pub fn database_known(db: &Path) -> bool {
    if db.is_file() || !matches!(checked_moved_target(db), Ok(None)) {
        return true;
    }
    let Some(dir) = db.parent() else { return false };
    read_storage_config(dir).is_ok_and(|config| {
        config
            .libraries
            .values()
            .filter_map(LibraryStorage::local_db)
            .any(|path| same_path(db, &path))
    })
}

/// Keep the stable launch path until `prepare` can verify the move chain,
/// including the selected machine's database location, off the UI thread.
pub fn default_db_path() -> Option<PathBuf> {
    let (current, legacy) = user_dir_candidates()?;
    let old = legacy.join("phoenix.db");
    Some(if database_known(&old) {
        old
    } else {
        current.join(DB_FILE)
    })
}

/// Where `dir/library-moved.json` says the database went.
pub fn read_moved(dir: &Path) -> Option<PathBuf> {
    #[derive(Deserialize)]
    struct Moved {
        db_path: PathBuf,
    }
    let text = std::fs::read_to_string(dir.join(MOVED_FILE)).ok()?;
    serde_json::from_str::<Moved>(&text).ok().map(|m| m.db_path)
}

/// Protect reserved catalog names even when a case-insensitive volume
/// resolves several spellings to the same file. A moved source can be
/// absent, so comparing only canonicalized paths would miss this case.
fn managed_name(name: &std::ffi::OsStr, expected: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        name.eq_ignore_ascii_case(expected)
    } else {
        name == expected
    }
}

/// A move record applies only to its source database. An unrelated scratch
/// file in the same directory may be opened independently.
pub(crate) fn checked_moved_target(db: &Path) -> std::io::Result<Option<PathBuf>> {
    let (Some(dir), Some(name)) = (db.parent(), db.file_name()) else {
        return Ok(None);
    };
    let path = dir.join(MOVED_FILE);
    require_plain(&path)?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    #[derive(Deserialize)]
    struct MoveRecord {
        from: Option<String>,
        db_path: PathBuf,
    }
    let moved: MoveRecord =
        serde_json::from_slice(&bytes).map_err(|e| invalid_record(&path, &e.to_string()))?;
    if let Some(from) = moved.from {
        if !managed_name(name, &from) {
            return Ok(None);
        }
    } else if !managed_name(name, DB_FILE) && !managed_name(name, "phoenix.db") {
        return Ok(None);
    }
    if !moved.db_path.is_absolute() || moved.db_path.file_name().is_none() {
        return Err(invalid_record(&path, "expected an absolute database path"));
    }
    Ok(Some(moved.db_path))
}

fn invalid_record(path: &Path, reason: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("Invalid {} ({reason})", path.display()),
    )
}

/// The stored library root, or `None` for an ordinary unlinked database.
pub fn read_library_root(db_path: &Path) -> Option<PathBuf> {
    checked_library_root(db_path).ok().flatten()
}

/// Startup and outgoing writes must distinguish an unlinked database from
/// a busy or unreadable catalog. Only a genuinely fresh database lacks the table.
fn checked_library_root(db_path: &Path) -> Result<Option<PathBuf>, LayoutError> {
    Ok(catalog_info(db_path)?.map(|info| info.root))
}

struct CatalogInfo {
    root: PathBuf,
    epoch: Option<String>,
}

/// Only for a locked, checkpointed copy or a published single-file snapshot.
/// A normal read-only open can create WAL sidecars on the library drive.
fn immutable_db(path: &Path) -> Result<rusqlite::Connection, LayoutError> {
    use percent_encoding::{NON_ALPHANUMERIC, percent_encode};
    use rusqlite::OpenFlags;
    let path = std::path::absolute(path)?;
    let encoded = percent_encode(path.as_os_str().as_encoded_bytes(), NON_ALPHANUMERIC);
    rusqlite::Connection::open_with_flags(
        format!("file:{encoded}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| LayoutError::Verify(format!("Cannot read {}: {e}", path.display())))
}

fn catalog_info(db_path: &Path) -> Result<Option<CatalogInfo>, LayoutError> {
    use rusqlite::OptionalExtension;
    let failed =
        |e: rusqlite::Error| LayoutError::Verify(format!("Cannot read {}: {e}", db_path.display()));
    let conn = if db_path
        .file_name()
        .is_some_and(|name| managed_name(name, SNAPSHOT_FILE))
    {
        immutable_db(db_path)?
    } else {
        rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(failed)?
    };
    let has_meta: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_meta')",
            [],
            |r| r.get(0),
        )
        .map_err(failed)?;
    if !has_meta {
        return Ok(None);
    }
    let info = conn
        .query_row(
            "SELECT value, (SELECT value FROM schema_meta WHERE key='suzaku_catalog_epoch')
             FROM schema_meta WHERE key = 'library_root' AND trim(value) != ''",
            [],
            |row| {
                Ok(CatalogInfo {
                    root: PathBuf::from(row.get::<_, String>(0)?),
                    epoch: row.get(1)?,
                })
            },
        )
        .optional()
        .map_err(failed)?;
    Ok(info)
}

/// `<root>/suzaku`.
pub fn library_data_dir(root: &Path) -> PathBuf {
    root.join(DATA_DIR_NAME)
}

/// Reject symbolic links and Windows junctions at managed file and directory boundaries.
/// A missing component is fine when the caller is about to create it.
pub use phoenix_core::atomic_fs::require_plain;

/// Never interpret corrupt or newer library storage as a fresh migration.
pub fn checked_manifest(root: &Path) -> std::io::Result<Option<Manifest>> {
    let dir = library_data_dir(root);
    let path = dir.join(MANIFEST_FILE);
    require_plain(&dir)?;
    require_plain(&path)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let parsed: Manifest = serde_json::from_str(&text).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Unreadable library manifest {}: {e}", path.display()),
        )
    })?;
    if parsed
        .catalog_epoch
        .as_ref()
        .is_some_and(|id| id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(invalid_record(&path, "invalid catalog identity"));
    }
    if parsed.version != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Unknown library storage version {}", parsed.version),
        ));
    }
    Ok(Some(parsed))
}

pub fn read_manifest(root: &Path) -> Option<Manifest> {
    checked_manifest(root).ok().flatten()
}

pub fn write_manifest(root: &Path, origin: &str) -> std::io::Result<()> {
    let dir = library_data_dir(root);
    require_plain(&dir)?;
    std::fs::create_dir_all(&dir)?;
    let manifest = Manifest {
        version: 1,
        origin: origin.to_string(),
        created_ms: now_ms(),
        catalog_epoch: None,
    };
    sync_directory(root)?;
    write_json_atomic(&dir.join(MANIFEST_FILE), &manifest)
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    require_plain(path)?;
    phoenix_core::atomic_fs::write(path, &json, phoenix_core::atomic_fs::WriteOptions::DURABLE)
}

/// Flush directory entries after publishing files on platforms with a
/// directory fsync. Windows' standard file API cannot flush directory handles.
pub use phoenix_core::atomic_fs::sync_directory;

/// A library's entry in `storage.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibraryStorage {
    /// Directory holding the live database instead of `<library>/suzaku/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_dir: Option<PathBuf>,
    /// A legacy local database can still be called phoenix.db.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_file: Option<String>,
    /// A database move to run at the next launch (before anything opens the database):
    /// `Some(None)` = into the library, `Some(Some(dir))` = into `dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_db_dir: Option<PendingDb>,
}

/// A requested database move: into `dir`, or (`None`) back into the library.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingDb {
    #[serde(default)]
    pub dir: Option<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StorageConfig {
    #[serde(default)]
    libraries: std::collections::BTreeMap<String, LibraryStorage>,
}

fn storage_key(root: &Path) -> String {
    let path = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let key = path.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        windows_key(&key)
    }
    #[cfg(not(windows))]
    {
        key
    }
}

// Keep the existing canonical (verbatim) key and cache hash even if the
// drive is currently unavailable and canonicalize returned no path.
#[cfg(any(windows, test))]
fn windows_key(path: &str) -> String {
    let path = path.replace('/', "\\").to_lowercase();
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let path = if let Some(share) = path.strip_prefix(r"\\") {
        format!(r"unc\{share}")
    } else {
        path.to_owned()
    };
    format!(r"\\?\{}", path.trim_end_matches('\\'))
}

fn read_storage_config(user_dir: &Path) -> std::io::Result<StorageConfig> {
    let path = user_dir.join(STORAGE_CONFIG_FILE);
    require_plain(&path)?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(StorageConfig::default()),
        Err(e) => return Err(e),
    };
    let config: StorageConfig =
        serde_json::from_slice(&bytes).map_err(|e| invalid_record(&path, &e.to_string()))?;
    #[cfg(windows)]
    let config = {
        let mut normalized = StorageConfig::default();
        for (key, value) in config.libraries {
            let entry = normalized
                .libraries
                .entry(windows_key(&key))
                .or_insert_with(|| value.clone());
            if entry != &value {
                return Err(invalid_record(
                    &path,
                    "conflicting locations for the same library",
                ));
            }
        }
        normalized
    };
    for storage in config.libraries.values() {
        if storage.db_dir.as_ref().is_some_and(|p| !p.is_absolute())
            || storage
                .pending_db_dir
                .as_ref()
                .and_then(|p| p.dir.as_ref())
                .is_some_and(|p| !p.is_absolute())
            || storage.db_file.as_deref().is_some_and(|name| {
                storage.db_dir.is_none()
                    || Path::new(name).file_name() != Some(std::ffi::OsStr::new(name))
            })
        {
            return Err(invalid_record(&path, "invalid database location"));
        }
    }
    Ok(config)
}

/// Read this machine's storage choice without treating unreadable preferences
/// as a request to open a second copy of the database.
pub fn library_storage(user_dir: &Path, root: &Path) -> std::io::Result<LibraryStorage> {
    Ok(read_storage_config(user_dir)?
        .libraries
        .remove(&storage_key(root))
        .unwrap_or_default())
}

impl LibraryStorage {
    fn local_db(&self) -> Option<PathBuf> {
        self.db_dir
            .as_ref()
            .map(|dir| dir.join(self.db_file.as_deref().unwrap_or(DB_FILE)))
    }
}

/// Updates this machine's storage choice for the library at `root` (atomic write).
pub fn update_library_storage(
    user_dir: &Path,
    root: &Path,
    change: impl FnOnce(&mut LibraryStorage),
) -> std::io::Result<()> {
    std::fs::create_dir_all(user_dir)?;
    let path = user_dir.join(STORAGE_CONFIG_FILE);
    let lock_path = user_dir.join("storage.lock");
    require_plain(&path)?;
    require_plain(&lock_path)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    lock.try_lock()
        .map_err(|_| std::io::Error::other("Another window is updating library storage."))?;
    let mut config = read_storage_config(user_dir)?;
    let entry = config.libraries.entry(storage_key(root)).or_default();
    change(entry);
    if let Some(dir) = &mut entry.db_dir {
        *dir = std::path::absolute(&*dir)?;
    }
    if let Some(dir) = entry.pending_db_dir.as_mut().and_then(|p| p.dir.as_mut()) {
        *dir = std::path::absolute(&*dir)?;
    }
    if *entry == LibraryStorage::default() {
        config.libraries.remove(&storage_key(root));
    }
    write_json_atomic(&user_dir.join(STORAGE_CONFIG_FILE), &config)
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        storage_key(a) == storage_key(b)
    }
    #[cfg(not(windows))]
    {
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        canon(a) == canon(b)
    }
}

/// The machine-local cache directory of a library.
fn cache_dir_for(root: &Path, user_dir: &Path) -> PathBuf {
    let key = blake3::hash(storage_key(root).as_bytes()).to_hex();
    user_dir.join("cache").join(&key.as_str()[..16])
}

/// Where the files of the database at `db_path` live. Pure: reads the database's
/// `library_root` and the manifest, never moves or writes anything (see [`prepare`] for that).
pub fn resolve(db_path: &Path, user_dir: Option<&Path>) -> Layout {
    let root = read_library_root(db_path);
    let Some(root) = root else {
        return Layout::legacy(db_path, None);
    };
    if read_manifest(&root).is_none() {
        return Layout::legacy(db_path, Some(root));
    }
    portable_layout(db_path, root, user_dir)
}

fn portable_layout(db_path: &Path, root: PathBuf, user_dir: Option<&Path>) -> Layout {
    let data_dir = library_data_dir(&root);
    let db_in_library = same_path(&parent_dir(db_path), &data_dir);
    Layout {
        db_path: db_path.to_path_buf(),
        cache_dir: user_dir.map_or_else(|| parent_dir(db_path), |u| cache_dir_for(&root, u)),
        data_dir,
        library_root: Some(root),
        portable: true,
        db_in_library,
    }
}

/// Whether `uploads` may be written to or removed from, given the adopted library: not when it
/// lies inside the Eagle library, except inside the library's own `suzaku/` folder.
pub use phoenix_core::atomic_fs::uploads_allowed;

#[cfg(test)]
mod tests;
