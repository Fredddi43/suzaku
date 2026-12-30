//! Scheduled, manual, pre-AI, and pre-restore versioned SQLite library backups and verified
//! restore pipeline.
//!
//! Versioned backups are intentionally separate from the single-file portable handoff snapshot
//! (`suzaku.snapshot.db`) managed by [`super::snapshot`] and [`super::handoff`], so cross-machine
//! portable handoff continues to work unchanged.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::migrate::{
    Held, check_space, checkpoint_truncate, lock_exclusive, reject_journals, verified_temp,
};
use super::{
    DB_FILE, LayoutError, MANIFEST_FILE, SNAPSHOT_FILE, catalog_info, checked_manifest,
    immutable_db, library_data_dir, now_ms, parent_dir, require_plain, same_path, storage_key,
    sync_directory, write_json_atomic,
};

/// How often the daemon and desktop fallback timer check whether a scheduled backup is due.
pub const BACKUP_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Default number of non-`PreRestore` snapshots retained after pruning.
pub const DEFAULT_BACKUP_RETENTION_COUNT: usize = 14;
/// Minimum valid retention count.
pub const MIN_BACKUP_RETENTION_COUNT: usize = 1;
/// Maximum valid retention count.
pub const MAX_BACKUP_RETENTION_COUNT: usize = 90;

/// Metadata schema version written to `backup-*.json` sidecars.
pub const BACKUP_METADATA_VERSION: u32 = 1;

const BACKUP_LOCK_FILE: &str = ".suzaku-backup.lock";
const BACKUP_FILE_PREFIX: &str = "backup-";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const WEEK_MS: i64 = 7 * DAY_MS;

/// Trigger reason recorded alongside every versioned backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupReason {
    Scheduled,
    Manual,
    PreAi,
    PreRestore,
}

impl BackupReason {
    /// Lowercase ASCII tag embedded in the snapshot filename.
    pub const fn file_tag(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
            Self::PreAi => "pre-ai",
            Self::PreRestore => "pre-restore",
        }
    }

    /// Short badge label shown in UI and CLI tables.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Scheduled => "Scheduled",
            Self::Manual => "Manual",
            Self::PreAi => "Pre-AI",
            Self::PreRestore => "Pre-Restore",
        }
    }
}

/// How frequently automatic scheduled backups run when enabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupCadence {
    #[default]
    Daily,
    Weekly,
}

impl BackupCadence {
    pub const ALL: [BackupCadence; 2] = [Self::Daily, Self::Weekly];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Daily => "Daily",
            Self::Weekly => "Weekly",
        }
    }

    pub const fn interval_ms(self) -> i64 {
        match self {
            Self::Daily => DAY_MS,
            Self::Weekly => WEEK_MS,
        }
    }
}

fn default_retention_count() -> usize {
    DEFAULT_BACKUP_RETENTION_COUNT
}

fn default_true() -> bool {
    true
}

/// Shared scheduled/pre-AI backup policy stored under `"backup"` in `desktop_settings.json`.
///
/// Both `phoenix-desktop` and `phoenixd` load this exact struct so their backup behavior never
/// diverges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupPrefs {
    /// Custom destination folder; empty uses `<app_data_dir>/backups/<library-slug>`.
    pub destination: String,
    /// Automatically create scheduled backups on [`Self::cadence`].
    pub backup_enabled: bool,
    /// `Daily` (24 hours) or `Weekly` (7 days).
    pub cadence: BackupCadence,
    /// Maximum number of non-`PreRestore` snapshots kept per library (`1..=90`, default `14`).
    #[serde(default = "default_retention_count")]
    pub retention_count: usize,
    /// Automatically save one verified `PreAi` checkpoint per UTC calendar day before the first
    /// mutating MCP tool call or assistant batch apply.
    #[serde(default = "default_true")]
    pub pre_ai_backup_enabled: bool,
}

impl Default for BackupPrefs {
    fn default() -> Self {
        Self {
            destination: String::new(),
            backup_enabled: false,
            cadence: BackupCadence::Daily,
            retention_count: DEFAULT_BACKUP_RETENTION_COUNT,
            pre_ai_backup_enabled: true,
        }
    }
}

impl BackupPrefs {
    /// Clamped retention count so a hand-edited settings file cannot prune to zero or explode.
    pub fn effective_retention_count(&self) -> usize {
        self.retention_count
            .clamp(MIN_BACKUP_RETENTION_COUNT, MAX_BACKUP_RETENTION_COUNT)
    }

    /// Trimmed custom destination path, or `None` when the default app-data folder should be used.
    pub fn custom_destination(&self) -> Option<PathBuf> {
        let trimmed = self.destination.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    }
}

/// Parses the `"backup"` section of a `desktop_settings.json` payload.
///
/// Fails closed on malformed JSON or wrong-typed `"backup"` fields; an omitted `"backup"` field
/// returns [`BackupPrefs::default`].
pub fn parse_backup_prefs_str(raw: &str) -> Result<BackupPrefs, LayoutError> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
        LayoutError::Verify(format!(
            "Invalid desktop_settings.json for backup policy: {e}"
        ))
    })?;
    let Some(obj) = value.as_object() else {
        return Err(LayoutError::Verify(
            "Invalid desktop_settings.json: expected a JSON object.".into(),
        ));
    };
    match obj.get("backup") {
        None | Some(serde_json::Value::Null) => Ok(BackupPrefs::default()),
        Some(section) => serde_json::from_value::<BackupPrefs>(section.clone()).map_err(|e| {
            LayoutError::Verify(format!(
                "Invalid backup policy in desktop_settings.json: {e}"
            ))
        }),
    }
}

/// Reads the shared [`BackupPrefs`] from `settings_path` (`desktop_settings.json`).
///
/// Returns [`BackupPrefs::default`] when the settings file does not exist yet. Fails closed if the
/// file exists but cannot be read or parsed.
pub fn read_backup_prefs(settings_path: &Path) -> Result<BackupPrefs, LayoutError> {
    require_plain(settings_path)?;
    match std::fs::read_to_string(settings_path) {
        Ok(raw) => parse_backup_prefs_str(&raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BackupPrefs::default()),
        Err(e) => Err(LayoutError::Io(e)),
    }
}

/// Structured metadata persisted atomically beside each snapshot (`<id>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupMetadata {
    pub version: u32,
    pub id: String,
    pub filename: String,
    pub created_at_ms: i64,
    pub reason: BackupReason,
    pub library_id: String,
    pub library_name: String,
    pub item_count: u64,
    pub schema_version: u32,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// One discovered backup snapshot and its sidecar metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupEntry {
    pub path: PathBuf,
    pub metadata_path: PathBuf,
    pub metadata: BackupMetadata,
}

/// Options controlling [`create_backup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupOptions {
    pub reason: BackupReason,
    /// When `Some(n)`, prune expired snapshots after the new backup verifies and persists.
    pub retention_count: Option<usize>,
    /// Optional explicit timestamp (for deterministic tests); defaults to [`now_ms`].
    pub now_ms: Option<i64>,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            reason: BackupReason::Manual,
            retention_count: Some(DEFAULT_BACKUP_RETENTION_COUNT),
            now_ms: None,
        }
    }
}

/// Result of creating a verified versioned backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupReport {
    pub entry: BackupEntry,
    pub pruned: Vec<PathBuf>,
}

/// Result of verifying a backup `.db` file prior to restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBackup {
    pub item_count: u64,
    pub schema_version: u32,
    pub size_bytes: u64,
    pub sha256: String,
    pub metadata: Option<BackupMetadata>,
}

/// Result of restoring a verified backup over a live database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub restored_db: PathBuf,
    pub source_backup: PathBuf,
    pub pre_restore_backup: BackupEntry,
    pub item_count: u64,
    pub schema_version: u32,
    pub catalog_epoch: Option<String>,
}

/// Computes a stable `(library_id, library_name)` fingerprint for a library.
pub fn library_identity(db_path: &Path, library_root: Option<&Path>) -> (String, String) {
    let identity_path = library_root.unwrap_or(db_path);
    let key = storage_key(identity_path);
    let hash = blake3::hash(key.as_bytes()).to_hex();
    let library_id = hash.as_str()[..16].to_string();

    let raw_name = library_root
        .and_then(|p| p.file_stem().or_else(|| p.file_name()))
        .or_else(|| db_path.file_stem().or_else(|| db_path.file_name()))
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "suzaku-library".to_string());
    (library_id, raw_name)
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 32 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "library".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Default per-library backup directory: `<base_user_dir>/backups/<slug>-<id>`.
pub fn default_backup_dir(
    base_user_dir: &Path,
    db_path: &Path,
    library_root: Option<&Path>,
) -> PathBuf {
    let (library_id, library_name) = library_identity(db_path, library_root);
    let slug = slugify(&library_name);
    let short_id = &library_id[..library_id.len().min(12)];
    base_user_dir
        .join("backups")
        .join(format!("{slug}-{short_id}"))
}

/// Resolves the effective backup destination directory from [`BackupPrefs`] and optional app-data
/// base directory.
pub fn resolve_backup_dir(
    prefs: &BackupPrefs,
    base_user_dir: Option<&Path>,
    db_path: &Path,
    library_root: Option<&Path>,
) -> Result<PathBuf, LayoutError> {
    if let Some(custom) = prefs.custom_destination() {
        return Ok(custom);
    }
    let base = base_user_dir.ok_or_else(|| {
        LayoutError::Unreachable(
            "No backup destination folder is configured and no app data directory is available."
                .into(),
        )
    })?;
    Ok(default_backup_dir(base, db_path, library_root))
}

fn reject_symlink_ancestors(path: &Path) -> Result<(), LayoutError> {
    require_plain(path)?;
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir.as_os_str().is_empty() || dir.parent().is_none() {
            break;
        }
        #[cfg(target_os = "macos")]
        if matches!(dir.to_str(), Some("/var" | "/tmp" | "/etc")) {
            break;
        }
        require_plain(dir)?;
        cur = dir.parent();
    }
    Ok(())
}

/// Validates a backup destination directory before any backup or restore.
///
/// Refuses unreachable paths, symlinks (on the directory or its ancestors), non-directories,
/// the live database path/directory itself, any ancestor containing the live database directly,
/// and any path inside an adopted Eagle library root. Containment and symlink checks run BEFORE
/// creating missing directories so an invalid path inside a library never creates directories
/// on disk.
pub fn validate_backup_destination(
    db_path: &Path,
    dest_dir: &Path,
    library_root: Option<&Path>,
    create_if_missing: bool,
) -> Result<PathBuf, LayoutError> {
    if dest_dir.as_os_str().is_empty() {
        return Err(LayoutError::Unreachable(
            "Backup destination folder is empty.".into(),
        ));
    }
    let abs_dest = std::path::absolute(dest_dir)?;
    reject_symlink_ancestors(&abs_dest)?;

    let abs_db = std::path::absolute(db_path)?;
    let db_parent = parent_dir(&abs_db);
    let canon_db_parent = std::fs::canonicalize(&db_parent).unwrap_or_else(|_| db_parent.clone());
    let canon_db = std::fs::canonicalize(&abs_db).unwrap_or_else(|_| {
        abs_db
            .file_name()
            .map_or_else(|| abs_db.clone(), |name| canon_db_parent.join(name))
    });
    let canon_root =
        library_root.map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));

    let check_containment = |resolved_dest: &Path| -> Result<(), LayoutError> {
        if resolved_dest == canon_db
            || resolved_dest == canon_db_parent
            || canon_db.starts_with(resolved_dest)
        {
            return Err(LayoutError::Verify(format!(
                "Backup destination {} cannot point to or contain the live database directory ({}).",
                abs_dest.display(),
                db_parent.display()
            )));
        }
        if let (Some(root), Some(c_root)) = (library_root, canon_root.as_deref())
            && (resolved_dest == c_root || resolved_dest.starts_with(c_root))
        {
            return Err(LayoutError::Verify(format!(
                "Backup destination {} cannot be inside the library folder ({}).",
                abs_dest.display(),
                root.display()
            )));
        }
        Ok(())
    };

    // Pre-check containment on the deepest existing canonical ancestor BEFORE creating anything.
    let pre_resolved = phoenix_core::atomic_fs::canonicalize_deepest_ancestor(&abs_dest);
    check_containment(&pre_resolved)?;

    match std::fs::symlink_metadata(&abs_dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(LayoutError::Verify(format!(
                    "Backup destination {} must not be a symbolic link.",
                    abs_dest.display()
                )));
            }
            if !meta.is_dir() {
                return Err(LayoutError::Verify(format!(
                    "Backup destination {} is not a directory.",
                    abs_dest.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if create_if_missing {
                std::fs::create_dir_all(&abs_dest).map_err(|err| {
                    LayoutError::Unreachable(format!(
                        "Cannot create backup destination {}: {err}",
                        abs_dest.display()
                    ))
                })?;
                reject_symlink_ancestors(&abs_dest)?;
            } else {
                return Err(LayoutError::Unreachable(format!(
                    "Backup destination {} does not exist.",
                    abs_dest.display()
                )));
            }
        }
        Err(e) => {
            return Err(LayoutError::Unreachable(format!(
                "Backup destination {} is unreachable: {e}",
                abs_dest.display()
            )));
        }
    }

    let canon_dest = std::fs::canonicalize(&abs_dest).map_err(|e| {
        LayoutError::Unreachable(format!(
            "Backup destination {} cannot be resolved: {e}",
            abs_dest.display()
        ))
    })?;
    check_containment(&canon_dest)?;
    Ok(canon_dest)
}

fn sql_err(ctx: &str) -> impl FnOnce(rusqlite::Error) -> LayoutError + '_ {
    move |e| LayoutError::Verify(format!("{ctx}: {e}"))
}

fn verify_sqlite_snapshot(
    path: &Path,
    expected: Option<(u32, u64)>,
) -> Result<(u32, u64), LayoutError> {
    let conn = immutable_db(path)?;
    let mut stmt = conn
        .prepare("PRAGMA quick_check")
        .map_err(sql_err("Failed to run PRAGMA quick_check on backup"))?;
    let checks: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(sql_err("Failed to execute PRAGMA quick_check"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_err("Failed to read PRAGMA quick_check result"))?;
    if checks.len() != 1 || !checks[0].eq_ignore_ascii_case("ok") {
        return Err(LayoutError::Verify(format!(
            "Backup failed SQLite integrity verification (PRAGMA quick_check: {}).",
            checks.join("; ")
        )));
    }

    let schema_version: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sql_err("Cannot read backup schema version"))?;
    if schema_version == 0 || schema_version > crate::schema::SCHEMA_VERSION {
        return Err(LayoutError::Verify(format!(
            "Backup schema version {schema_version} is not compatible with this Suzaku version (supported: 1..={}).",
            crate::schema::SCHEMA_VERSION
        )));
    }

    for required in ["items", "folders", "tags", "schema_meta"] {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [required],
                |r| r.get(0),
            )
            .map_err(sql_err("Cannot inspect backup schema tables"))?;
        if !exists {
            return Err(LayoutError::Verify(format!(
                "Backup is missing required Suzaku table `{required}`."
            )));
        }
    }

    let item_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .map_err(sql_err("Cannot count items in backup"))?;
    let item_count = u64::try_from(item_count).unwrap_or(0);

    if let Some((exp_ver, exp_items)) = expected
        && (schema_version != exp_ver || item_count != exp_items)
    {
        return Err(LayoutError::Verify(format!(
            "Backup verification mismatch: expected schema v{exp_ver} with {exp_items} items, found v{schema_version} with {item_count} items."
        )));
    }

    Ok((schema_version, item_count))
}

fn backup_scratch(dir: &Path) -> Result<NamedTempFile, LayoutError> {
    let key = blake3::hash(storage_key(dir).as_bytes()).to_hex();
    let prefix = format!(".suzaku-backup-{}-", &key[..16]);
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(tail) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        let token = tail
            .strip_suffix("-journal")
            .or_else(|| tail.strip_suffix("-wal"))
            .or_else(|| tail.strip_suffix("-shm"))
            .unwrap_or(tail);
        if token.len() == 16
            && token.bytes().all(|b| b.is_ascii_alphanumeric())
            && entry.file_type()?.is_file()
            && require_plain(&entry.path()).is_ok()
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(tempfile::Builder::new()
        .prefix(&prefix)
        .rand_bytes(16)
        .tempfile_in(dir)?)
}

fn next_backup_paths(
    dest_dir: &Path,
    created_at_ms: i64,
    reason: BackupReason,
) -> Result<(String, PathBuf, PathBuf), LayoutError> {
    let stamp = phoenix_core::time::format_utc_compact(created_at_ms);
    let base_id = format!("{BACKUP_FILE_PREFIX}{stamp}-{}", reason.file_tag());
    for attempt in 0u32..1000 {
        let id = if attempt == 0 {
            base_id.clone()
        } else {
            format!("{base_id}-{attempt}")
        };
        let db_path = dest_dir.join(format!("{id}.db"));
        let meta_path = dest_dir.join(format!("{id}.json"));
        require_plain(&db_path)?;
        require_plain(&meta_path)?;
        if !db_path.try_exists()? && !meta_path.try_exists()? {
            return Ok((id, db_path, meta_path));
        }
    }
    Err(LayoutError::Verify(
        "Could not allocate a unique backup filename in the destination folder.".into(),
    ))
}

fn probe_live_source(
    tx: &rusqlite::Transaction<'_>,
) -> Result<(u32, u64, u64, Option<PathBuf>), LayoutError> {
    let schema_version: u32 = tx
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sql_err("Cannot read live database schema version"))?;
    let item_count: i64 = tx
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .map_err(sql_err("Cannot count live database items"))?;
    let pages: u64 = tx
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .map_err(sql_err("Cannot read live database page count"))?;
    let page_size: u64 = tx
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .map_err(sql_err("Cannot read live database page size"))?;
    let bytes = pages.saturating_mul(page_size);
    let library_root = tx
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'library_root' AND trim(value) != ''",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .map(PathBuf::from);
    Ok((
        schema_version,
        u64::try_from(item_count).unwrap_or(0),
        bytes,
        library_root,
    ))
}

type StagedHook<'a> = &'a mut dyn FnMut(&Path) -> Result<(), LayoutError>;

/// Core backup creation helper. Assumes caller already holds `.suzaku-backup.lock` in `dest_dir`
/// and either a shared lease or an exclusive lock on `db_path`.
fn create_backup_under_locks(
    db_path: &Path,
    canon_dest: &Path,
    options: BackupOptions,
    on_before_persist: Option<StagedHook<'_>>,
) -> Result<BackupReport, LayoutError> {
    let created_at_ms = options.now_ms.unwrap_or_else(now_ms);
    let tmp = backup_scratch(canon_dest)?;

    let (schema_version, item_count, library_root) = {
        let mut src = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(sql_err("Cannot open live database for backup"))?;
        src.busy_timeout(Duration::from_secs(10))
            .map_err(sql_err("Cannot configure live database busy timeout"))?;
        let tx = src
            .transaction()
            .map_err(sql_err("Cannot start read transaction for backup"))?;
        let (schema_version, item_count, bytes, library_root) = probe_live_source(&tx)?;
        // Re-validate against library_root discovered inside the transaction.
        if let Some(root) = library_root.as_deref() {
            let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            if canon_dest == canon_root || canon_dest.starts_with(&canon_root) {
                return Err(LayoutError::Verify(format!(
                    "Backup destination {} cannot be inside the library folder ({}).",
                    canon_dest.display(),
                    root.display()
                )));
            }
        }
        check_space(canon_dest, bytes.saturating_add(64 * 1024))?;

        let mut dest =
            Connection::open(tmp.path()).map_err(sql_err("Cannot open staged backup file"))?;
        {
            let backup = Backup::new(&tx, &mut dest)
                .map_err(sql_err("Cannot initialize SQLite online backup"))?;
            loop {
                match backup
                    .step(1024)
                    .map_err(sql_err("SQLite online backup step failed"))?
                {
                    StepResult::Done => break,
                    StepResult::More => std::thread::yield_now(),
                    _ => {
                        return Err(LayoutError::Busy(
                            "The library was busy during backup. Retry later.".into(),
                        ));
                    }
                }
            }
        }
        tx.commit()
            .map_err(sql_err("Cannot finish backup read transaction"))?;
        dest.pragma_update(None, "journal_mode", "DELETE")
            .map_err(sql_err("Cannot finalize staged backup journal mode"))?;
        (schema_version, item_count, library_root)
    };

    // Staged file is now completely detached from the live DB. Verify integrity before persisting.
    verify_sqlite_snapshot(tmp.path(), Some((schema_version, item_count)))?;
    tmp.as_file().sync_all()?;

    let size_bytes = tmp.as_file().metadata()?.len();
    let sha256 = phoenix_core::atomic_fs::sha256_file(tmp.path())?;

    if let Some(hook) = on_before_persist {
        hook(tmp.path())?;
    }

    let (id, target_db, target_meta) =
        next_backup_paths(canon_dest, created_at_ms, options.reason)?;
    if same_path(db_path, &target_db)
        || target_db
            .file_name()
            .is_some_and(|n| super::managed_name(n, SNAPSHOT_FILE))
    {
        return Err(LayoutError::Verify(
            "Backup target path collides with a reserved live or handoff database file.".into(),
        ));
    }
    reject_journals(&target_db)?;

    let (library_id, library_name) = library_identity(db_path, library_root.as_deref());
    let filename = target_db
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{id}.db"));

    tmp.persist_noclobber(&target_db).map_err(|e| e.error)?;
    sync_directory(canon_dest)?;

    let metadata = BackupMetadata {
        version: BACKUP_METADATA_VERSION,
        id,
        filename,
        created_at_ms,
        reason: options.reason,
        library_id: library_id.clone(),
        library_name,
        item_count,
        schema_version,
        size_bytes,
        sha256: Some(sha256),
    };
    if let Err(err) = write_json_atomic(&target_meta, &metadata) {
        // Avoid leaving an unindexed orphan .db if metadata persistence failed.
        let _ = std::fs::remove_file(&target_db);
        return Err(LayoutError::Io(err));
    }
    sync_directory(canon_dest)?;

    let entry = BackupEntry {
        path: target_db,
        metadata_path: target_meta,
        metadata,
    };

    // Prune expired backups ONLY AFTER the newly created snapshot verified and persisted cleanly.
    let pruned = match options.retention_count {
        Some(keep) => prune_backups_locked(
            canon_dest,
            &library_id,
            options.reason,
            keep,
            &entry.metadata.id,
        )?,
        None => Vec::new(),
    };

    Ok(BackupReport { entry, pruned })
}

fn prune_backups_locked(
    canon_dest: &Path,
    library_id: &str,
    created_reason: BackupReason,
    retention_count: usize,
    protect_id: &str,
) -> Result<Vec<PathBuf>, LayoutError> {
    // PreRestore safety snapshots are never auto-pruned.
    if created_reason == BackupReason::PreRestore {
        return Ok(Vec::new());
    }
    let entries = list_backups_unchecked_dir(canon_dest, Some(library_id))?;
    let keep = retention_count.clamp(MIN_BACKUP_RETENTION_COUNT, MAX_BACKUP_RETENTION_COUNT);
    let mut pruned = Vec::new();
    let mut kept = 0usize;
    for entry in entries
        .into_iter()
        .filter(|e| e.metadata.reason != BackupReason::PreRestore)
    {
        if entry.metadata.id == protect_id || kept < keep {
            kept += 1;
            continue;
        }
        remove_backup_entry(&entry)?;
        pruned.push(entry.path);
    }

    if !pruned.is_empty() {
        sync_directory(canon_dest)?;
    }
    Ok(pruned)
}

fn remove_backup_entry(entry: &BackupEntry) -> Result<(), LayoutError> {
    require_plain(&entry.path)?;
    require_plain(&entry.metadata_path)?;
    if entry.path.try_exists()? {
        std::fs::remove_file(&entry.path)?;
    }
    if entry.metadata_path.try_exists()? {
        std::fs::remove_file(&entry.metadata_path)?;
    }
    Ok(())
}

/// Creates a verified online SQLite backup in `dest_dir` with an atomic JSON sidecar, optionally
/// pruning expired backups only after verification and persistence succeed.
///
/// Works for both local and portable libraries and writes zero files into the library directory.
pub fn create_backup(
    db_path: &Path,
    dest_dir: &Path,
    options: BackupOptions,
) -> Result<BackupReport, LayoutError> {
    create_backup_with_hook(db_path, dest_dir, options, None)
}

fn create_backup_with_hook(
    db_path: &Path,
    dest_dir: &Path,
    options: BackupOptions,
    on_before_persist: Option<StagedHook<'_>>,
) -> Result<BackupReport, LayoutError> {
    require_plain(db_path)?;
    require_plain(&parent_dir(db_path))?;
    if !db_path.is_file() {
        return Err(LayoutError::Unreachable(format!(
            "Live database {} does not exist.",
            db_path.display()
        )));
    }
    let library_root = catalog_info(db_path)?.map(|info| info.root);
    let canon_dest = validate_backup_destination(db_path, dest_dir, library_root.as_deref(), true)?;
    let _lease = crate::writer::shared_lease(db_path)?;
    let _lock = lock_exclusive(
        &canon_dest.join(BACKUP_LOCK_FILE),
        "Another library backup or restore is already in progress.",
    )?;
    create_backup_under_locks(db_path, &canon_dest, options, on_before_persist)
}

/// Checks whether a `Scheduled` backup is due and, if so, creates, verifies, and prunes it under
/// the destination lock (deduplicating cleanly across `phoenixd` and `phoenix-desktop`).
pub fn run_scheduled_backup_if_due(
    db_path: &Path,
    dest_dir: &Path,
    cadence: BackupCadence,
    retention_count: usize,
    now_ms: i64,
) -> Result<Option<BackupReport>, LayoutError> {
    require_plain(db_path)?;
    if !db_path.is_file() {
        return Ok(None);
    }
    let library_root = catalog_info(db_path)?.map(|info| info.root);
    let canon_dest = validate_backup_destination(db_path, dest_dir, library_root.as_deref(), true)?;
    let _lease = crate::writer::shared_lease(db_path)?;
    let _lock = match lock_exclusive(
        &canon_dest.join(BACKUP_LOCK_FILE),
        "Another library backup is already in progress.",
    ) {
        Ok(held) => held,
        Err(LayoutError::Busy(_)) => return Ok(None),
        Err(e) => return Err(e),
    };

    let (library_id, _) = library_identity(db_path, library_root.as_deref());
    let existing = list_backups_unchecked_dir(&canon_dest, Some(&library_id))?;
    let latest_scheduled_ms = existing
        .iter()
        .filter(|e| e.metadata.reason == BackupReason::Scheduled)
        .map(|e| e.metadata.created_at_ms)
        .max();
    if let Some(last_ms) = latest_scheduled_ms
        && now_ms.saturating_sub(last_ms) < cadence.interval_ms()
    {
        return Ok(None);
    }

    let report = create_backup_under_locks(
        db_path,
        &canon_dest,
        BackupOptions {
            reason: BackupReason::Scheduled,
            retention_count: Some(retention_count),
            now_ms: Some(now_ms),
        },
        None,
    )?;
    Ok(Some(report))
}

/// Ensures at least one verified `PreAi` backup exists for this library on the UTC calendar day of
/// `now_ms`. Returns `Ok(None)` when one already exists for today (including across restarts).
pub fn ensure_pre_ai_backup_for_day(
    db_path: &Path,
    dest_dir: &Path,
    retention_count: usize,
    now_ms: i64,
) -> Result<Option<BackupReport>, LayoutError> {
    require_plain(db_path)?;
    if !db_path.is_file() {
        return Ok(None);
    }
    let library_root = catalog_info(db_path)?.map(|info| info.root);
    let canon_dest = validate_backup_destination(db_path, dest_dir, library_root.as_deref(), true)?;
    let _lease = crate::writer::shared_lease(db_path)?;
    let _lock = lock_exclusive(
        &canon_dest.join(BACKUP_LOCK_FILE),
        "Another library backup is already in progress.",
    )?;

    let (library_id, _) = library_identity(db_path, library_root.as_deref());
    let today = phoenix_core::time::utc_day_key(now_ms);
    let existing = list_backups_unchecked_dir(&canon_dest, Some(&library_id))?;
    let already_today = existing.iter().any(|entry| {
        entry.metadata.reason == BackupReason::PreAi
            && phoenix_core::time::utc_day_key(entry.metadata.created_at_ms) == today
    });
    if already_today {
        return Ok(None);
    }

    let report = create_backup_under_locks(
        db_path,
        &canon_dest,
        BackupOptions {
            reason: BackupReason::PreAi,
            retention_count: Some(retention_count),
            now_ms: Some(now_ms),
        },
        None,
    )?;
    Ok(Some(report))
}

/// Lists versioned backups stored in `dest_dir`, newest first.
///
/// Returns an empty list if `dest_dir` does not exist yet. Rejects symlinks.
pub fn list_backups(
    dest_dir: &Path,
    library_id_filter: Option<&str>,
) -> Result<Vec<BackupEntry>, LayoutError> {
    if dest_dir.as_os_str().is_empty() {
        return Ok(Vec::new());
    }
    let abs_dest = std::path::absolute(dest_dir)?;
    reject_symlink_ancestors(&abs_dest)?;
    match std::fs::symlink_metadata(&abs_dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(LayoutError::Verify(format!(
                    "Backup destination {} must not be a symbolic link.",
                    abs_dest.display()
                )));
            }
            if !meta.is_dir() {
                return Err(LayoutError::Verify(format!(
                    "Backup destination {} is not a directory.",
                    abs_dest.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(LayoutError::Unreachable(format!(
                "Cannot access backup destination {}: {e}",
                abs_dest.display()
            )));
        }
    }
    let canon_dest = std::fs::canonicalize(&abs_dest)?;
    list_backups_unchecked_dir(&canon_dest, library_id_filter)
}

fn list_backups_unchecked_dir(
    canon_dest: &Path,
    library_id_filter: Option<&str>,
) -> Result<Vec<BackupEntry>, LayoutError> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(canon_dest)? {
        let item = item?;
        let name = item.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(stem) = name_str.strip_suffix(".json") else {
            continue;
        };
        if !stem.starts_with(BACKUP_FILE_PREFIX) {
            continue;
        }
        let expected_db_name = format!("{stem}.db");
        let meta_path = item.path();
        if require_plain(&meta_path).is_err() {
            continue;
        }
        let Ok(file_meta) = std::fs::symlink_metadata(&meta_path) else {
            continue;
        };
        if !file_meta.is_file() || file_meta.file_type().is_symlink() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(metadata) = serde_json::from_str::<BackupMetadata>(&raw) else {
            continue;
        };
        if let Some(expected_lib) = library_id_filter
            && metadata.library_id != expected_lib
        {
            continue;
        }
        // Require the sidecar's `filename` to match its exact `<stem>.db` so a crafted sidecar
        // in a shared directory can never list or prune an unrelated file.
        if metadata.filename != expected_db_name
            || Path::new(&metadata.filename).file_name()
                != Some(std::ffi::OsStr::new(&metadata.filename))
        {
            continue;
        }
        let db_path = canon_dest.join(&metadata.filename);
        if require_plain(&db_path).is_err() {
            continue;
        }
        let Ok(db_meta) = std::fs::symlink_metadata(&db_path) else {
            continue;
        };
        if !db_meta.is_file() || db_meta.file_type().is_symlink() {
            continue;
        }
        entries.push(BackupEntry {
            path: db_path,
            metadata_path: meta_path,
            metadata,
        });
    }
    entries.sort_by(|a, b| {
        b.metadata
            .created_at_ms
            .cmp(&a.metadata.created_at_ms)
            .then_with(|| b.metadata.id.cmp(&a.metadata.id))
    });
    Ok(entries)
}

/// Verifies a backup `.db` file: rejects symlinks and stray SQLite journals, checks sidecar
/// SHA-256 (when present), runs `PRAGMA quick_check`, and verifies Suzaku schema compatibility.
pub fn verify_backup(backup_path: &Path) -> Result<VerifiedBackup, LayoutError> {
    let abs_backup = std::path::absolute(backup_path)?;
    reject_symlink_ancestors(&abs_backup)?;
    let meta = std::fs::symlink_metadata(&abs_backup).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            LayoutError::Unreachable(format!(
                "Backup file {} does not exist.",
                abs_backup.display()
            ))
        } else {
            LayoutError::Io(e)
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(LayoutError::Verify(format!(
            "Backup path {} must be a regular non-symlink file.",
            abs_backup.display()
        )));
    }
    reject_journals(&abs_backup)?;

    let sha256 = phoenix_core::atomic_fs::sha256_file(&abs_backup)?;
    let size_bytes = meta.len();

    // If a sibling `.json` metadata sidecar exists, validate its integrity & checksum too.
    let sidecar_path = abs_backup.with_extension("json");
    let metadata = if sidecar_path.try_exists()? {
        require_plain(&sidecar_path)?;
        let raw = std::fs::read_to_string(&sidecar_path)?;
        let parsed: BackupMetadata = serde_json::from_str(&raw).map_err(|e| {
            LayoutError::Verify(format!(
                "Backup metadata sidecar {} is unreadable: {e}",
                sidecar_path.display()
            ))
        })?;
        if let Some(expected_sha) = parsed.sha256.as_deref()
            && !expected_sha.eq_ignore_ascii_case(&sha256)
        {
            return Err(LayoutError::Verify(format!(
                "Backup {} failed SHA-256 verification (file may be corrupted or modified).",
                abs_backup.display()
            )));
        }
        Some(parsed)
    } else {
        None
    };

    let (schema_version, item_count) = verify_sqlite_snapshot(&abs_backup, None)?;
    Ok(VerifiedBackup {
        item_count,
        schema_version,
        size_bytes,
        sha256,
        metadata,
    })
}

fn writer_lock_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".writer.lock");
    PathBuf::from(name)
}

fn remove_sqlite_sidecars(db: &Path) -> Result<(), LayoutError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = db.as_os_str().to_owned();
        sidecar.push(suffix);
        let path = PathBuf::from(sidecar);
        require_plain(&path)?;
        if path.try_exists()? {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Verified restore pipeline for both local and portable libraries:
/// 1. Validates destination/source paths and verifies `backup_path` (`PRAGMA quick_check`, schema,
///    and sidecar SHA-256).
/// 2. Acquires exclusive locks on the live database (failing closed if another Suzaku window,
///    `suzakud`, or CLI process holds the library open).
/// 3. Saves a verified `PreRestore` safety backup of the current live database FIRST (if this
///    fails, aborts with zero modification to the live database).
/// 4. Checkpoints the live WAL, stages & re-verifies the restored database (promoting
///    `catalog_epoch` for portable libraries just like `handoff.rs`), removes stale WAL/SHM
///    sidecars, and atomically replaces the live database.
pub fn restore_backup(
    db_path: &Path,
    backup_path: &Path,
    safety_backup_dir: &Path,
    _user_dir: Option<&Path>,
) -> Result<RestoreReport, LayoutError> {
    restore_backup_with_hook(db_path, backup_path, safety_backup_dir, None)
}

fn restore_backup_with_hook(
    db_path: &Path,
    backup_path: &Path,
    safety_backup_dir: &Path,
    on_before_replace: Option<StagedHook<'_>>,
) -> Result<RestoreReport, LayoutError> {
    let abs_db = std::path::absolute(db_path)?;
    let abs_backup = std::path::absolute(backup_path)?;
    let db_dir = parent_dir(&abs_db);
    require_plain(&db_dir)?;
    require_plain(&abs_db)?;
    if !abs_db.is_file() {
        return Err(LayoutError::Unreachable(format!(
            "Live database {} does not exist.",
            abs_db.display()
        )));
    }
    if same_path(&abs_db, &abs_backup) {
        return Err(LayoutError::Verify(
            "Cannot restore the live database onto itself.".into(),
        ));
    }

    // 1. Verify the backup completely before taking exclusive locks or touching the live DB.
    let verified = verify_backup(&abs_backup)?;

    let live_info = catalog_info(&abs_db)?;
    let live_root = live_info.as_ref().map(|i| i.root.clone());
    let (live_library_id, _) = library_identity(&abs_db, live_root.as_deref());
    if let Some(meta) = verified.metadata.as_ref()
        && meta.library_id != live_library_id
    {
        return Err(LayoutError::Verify(format!(
            "Cannot restore backup {}: it belongs to a different library ({}, id {}) than the active library (id {}).",
            abs_backup.display(),
            meta.library_name,
            meta.library_id,
            live_library_id,
        )));
    }
    let backup_info = catalog_info(&abs_backup)?;
    let backup_root = backup_info.as_ref().map(|i| i.root.as_path());
    match (live_root.as_deref(), backup_root) {
        (Some(live_r), Some(bk_r)) if !same_path(live_r, bk_r) => {
            return Err(LayoutError::Verify(format!(
                "Cannot restore backup {}: its library root ({}) does not match the active library ({}).",
                abs_backup.display(),
                bk_r.display(),
                live_r.display(),
            )));
        }
        (Some(live_r), None) => {
            return Err(LayoutError::Verify(format!(
                "Cannot restore backup {}: it has no library root and cannot overwrite the adopted library at {}.",
                abs_backup.display(),
                live_r.display(),
            )));
        }
        (None, Some(bk_r)) => {
            return Err(LayoutError::Verify(format!(
                "Cannot restore backup {}: it belongs to the adopted library at {} and cannot overwrite an unlinked database.",
                abs_backup.display(),
                bk_r.display(),
            )));
        }
        _ => {}
    }

    let canon_safety =
        validate_backup_destination(&abs_db, safety_backup_dir, live_root.as_deref(), true)?;

    // 2. Acquire exclusive locks across the live DB (and portable library data dir if applicable).
    let mut locks: Vec<Held> = Vec::new();
    let mut locked_paths: HashSet<PathBuf> = HashSet::new();
    let mut take_lock = |path: PathBuf, msg: &str| -> Result<(), LayoutError> {
        let key = std::fs::canonicalize(parent_dir(&path))
            .unwrap_or_else(|_| parent_dir(&path))
            .join(path.file_name().unwrap_or_default());
        if locked_paths.insert(key) {
            locks.push(lock_exclusive(&path, msg)?);
        }
        Ok(())
    };

    take_lock(
        db_dir.join("migration.lock"),
        "Another Suzaku process is preparing this library.",
    )?;
    take_lock(
        writer_lock_path(&abs_db),
        "Another Suzaku process (suzakud or a CLI task) is writing this library. Stop it before restoring.",
    )?;
    take_lock(
        crate::writer::in_use_path(&abs_db),
        "Close all Suzaku windows and the background server using this library before restoring.",
    )?;

    let portable_manifest = if let Some(root) = live_root.as_deref() {
        if let Some(manifest) = checked_manifest(root)? {
            let data_dir = library_data_dir(root);
            require_plain(&data_dir)?;
            take_lock(
                data_dir.join("migration.lock"),
                "Another Suzaku process is preparing this portable library.",
            )?;
            take_lock(
                crate::writer::in_use_path(&data_dir.join(DB_FILE)),
                "Close the portable library on every window and server before restoring.",
            )?;
            take_lock(
                data_dir.join("snapshot.lock"),
                "A portable snapshot is currently being written. Retry once it finishes.",
            )?;
            Some((root.to_path_buf(), data_dir, manifest))
        } else {
            None
        }
    } else {
        None
    };

    take_lock(
        canon_safety.join(BACKUP_LOCK_FILE),
        "Another library backup or restore is already in progress.",
    )?;

    // 3. Save a verified PreRestore safety backup of the current live DB FIRST.
    // If this fails for any reason, abort with zero modification to the live DB.
    let pre_restore_report = create_backup_under_locks(
        &abs_db,
        &canon_safety,
        BackupOptions {
            reason: BackupReason::PreRestore,
            retention_count: None,
            now_ms: None,
        },
        None,
    )?;

    // 4. Verify no unpinned SQLite connection holds the live DB open and flush its WAL.
    checkpoint_truncate(&abs_db)?;

    // 5. Stage a verified copy of the backup into the live DB's directory.
    check_space(&db_dir, verified.size_bytes.saturating_add(64 * 1024))?;
    let tmp = verified_temp(&abs_backup, &db_dir, None)?;
    verify_sqlite_snapshot(
        tmp.path(),
        Some((verified.schema_version, verified.item_count)),
    )?;

    // 6. Promote `catalog_epoch` for portable libraries so stale copies on other machines diverge
    // cleanly rather than silently overwriting the restored catalog.
    let mut updated_manifest = None;
    let mut promoted_epoch = None;
    if let Some((root, data_dir, mut manifest)) = portable_manifest {
        let failed = |e: rusqlite::Error| {
            LayoutError::Verify(format!("Cannot prepare restored portable database: {e}"))
        };
        {
            let mut conn =
                Connection::open_with_flags(tmp.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)
                    .map_err(failed)?;
            conn.execute_batch(
                "PRAGMA trusted_schema=OFF; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;",
            )
            .map_err(failed)?;
            let tx = conn.transaction().map_err(failed)?;
            let epoch: String = tx
                .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
                .map_err(failed)?;
            tx.execute(
                "INSERT OR REPLACE INTO schema_meta(key, value) VALUES ('suzaku_catalog_epoch', ?1), ('library_root', ?2)",
                rusqlite::params![epoch, root.to_string_lossy()],
            )
            .map_err(failed)?;
            tx.commit().map_err(failed)?;
            manifest.catalog_epoch = Some(epoch.clone());
            promoted_epoch = Some(epoch);
        }
        tmp.as_file().sync_all()?;
        verify_sqlite_snapshot(
            tmp.path(),
            Some((verified.schema_version, verified.item_count)),
        )?;
        updated_manifest = Some((data_dir, manifest));
    } else {
        tmp.as_file().sync_all()?;
    }

    if let Some(hook) = on_before_replace {
        hook(tmp.path())?;
    }

    // 7. Remove stale WAL/SHM/journal sidecars and atomically replace the live DB.
    remove_sqlite_sidecars(&abs_db)?;
    tmp.persist(&abs_db).map_err(|e| e.error)?;
    sync_directory(&db_dir)?;

    if let Some((data_dir, manifest)) = updated_manifest {
        write_json_atomic(&data_dir.join(MANIFEST_FILE), &manifest)?;
    }

    // Final sanity check that the restored live database passes quick_check.
    verify_sqlite_snapshot(
        &abs_db,
        Some((verified.schema_version, verified.item_count)),
    )?;
    drop(locks);

    Ok(RestoreReport {
        restored_db: abs_db,
        source_backup: abs_backup,
        pre_restore_backup: pre_restore_report.entry,
        item_count: verified.item_count,
        schema_version: verified.schema_version,
        catalog_epoch: promoted_epoch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;

    fn seed_item(db: &PhoenixDb, id: i64, name: &str) {
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                 VALUES (?1, ?2, ?3, 'png', 'image', 1000, 1000, '')",
                rusqlite::params![id, format!("BKITEM{id:07}"), name],
            )
            .unwrap();
    }

    fn item_names(path: &Path) -> Vec<String> {
        let db = PhoenixDb::open(path).unwrap();
        let mut stmt = db
            .conn()
            .prepare("SELECT name FROM items ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn online_backup_creates_verified_snapshot_with_metadata_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("suzaku.db");
        let dest = root.path().join("backups");
        let db = PhoenixDb::open(&db_path).unwrap();
        seed_item(&db, 1, "alpha");
        seed_item(&db, 2, "beta");

        let report = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::Manual,
                retention_count: Some(14),
                now_ms: Some(1_767_116_700_000),
            },
        )
        .unwrap();

        assert!(report.entry.path.is_file());
        assert!(report.entry.metadata_path.is_file());
        assert_eq!(report.entry.metadata.reason, BackupReason::Manual);
        assert_eq!(report.entry.metadata.item_count, 2);
        assert_eq!(
            report.entry.metadata.schema_version,
            crate::schema::SCHEMA_VERSION
        );
        assert!(report.entry.metadata.size_bytes > 0);
        assert!(report.entry.metadata.sha256.is_some());
        assert!(report.pruned.is_empty());

        let verified = verify_backup(&report.entry.path).unwrap();
        assert_eq!(verified.item_count, 2);
        assert_eq!(verified.schema_version, crate::schema::SCHEMA_VERSION);
        assert_eq!(
            Some(verified.sha256.as_str()),
            report.entry.metadata.sha256.as_deref()
        );

        let listed = list_backups(&dest, Some(&report.entry.metadata.library_id)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].metadata, report.entry.metadata);
    }

    #[test]
    fn retention_prunes_only_after_verified_write_and_preserves_pre_restore() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("suzaku.db");
        let dest = root.path().join("backups");
        let db = PhoenixDb::open(&db_path).unwrap();
        seed_item(&db, 1, "one");

        // Create a PreRestore safety backup first — normal retention pruning must keep it.
        let safety = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::PreRestore,
                retention_count: None,
                now_ms: Some(1_700_000_000_000),
            },
        )
        .unwrap();

        let b1 = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::Scheduled,
                retention_count: Some(2),
                now_ms: Some(1_700_000_100_000),
            },
        )
        .unwrap();
        let b2 = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::Scheduled,
                retention_count: Some(2),
                now_ms: Some(1_700_000_200_000),
            },
        )
        .unwrap();

        // A failed backup attempt must NOT prune b1 or b2.
        let mut fail_hook = |_staged: &Path| -> Result<(), LayoutError> {
            Err(LayoutError::Verify(
                "simulated failure before persist".into(),
            ))
        };
        assert!(
            create_backup_with_hook(
                &db_path,
                &dest,
                BackupOptions {
                    reason: BackupReason::Scheduled,
                    retention_count: Some(1),
                    now_ms: Some(1_700_000_300_000),
                },
                Some(&mut fail_hook),
            )
            .is_err()
        );
        assert!(b1.entry.path.exists());
        assert!(b2.entry.path.exists());

        // Now a successful 3rd scheduled backup with keep=2 prunes b1, keeps b2 + b3 + safety.
        let b3 = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::Scheduled,
                retention_count: Some(2),
                now_ms: Some(1_700_000_400_000),
            },
        )
        .unwrap();
        assert_eq!(b3.pruned, vec![b1.entry.path.clone()]);
        assert!(!b1.entry.path.exists());
        assert!(!b1.entry.metadata_path.exists());
        assert!(b2.entry.path.exists());
        assert!(b3.entry.path.exists());
        assert!(
            safety.entry.path.exists(),
            "PreRestore safety backup must not be pruned by scheduled retention"
        );
    }

    #[test]
    fn guardrails_reject_live_db_dir_symlinks_and_corrupt_snapshots() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("suzaku.db");
        let db = PhoenixDb::open(&db_path).unwrap();
        seed_item(&db, 1, "item");
        drop(db);

        // Live DB parent directory and live DB file itself must be refused.
        assert!(create_backup(&db_path, root.path(), BackupOptions::default()).is_err());
        assert!(create_backup(&db_path, &db_path, BackupOptions::default()).is_err());

        // Symlink destination must be refused.
        #[cfg(unix)]
        {
            let real_dir = root.path().join("real-backups");
            std::fs::create_dir_all(&real_dir).unwrap();
            let sym_dir = root.path().join("sym-backups");
            std::os::unix::fs::symlink(&real_dir, &sym_dir).unwrap();
            assert!(create_backup(&db_path, &sym_dir, BackupOptions::default()).is_err());
            assert!(
                create_backup(&db_path, &sym_dir.join("nested"), BackupOptions::default()).is_err()
            );
            assert!(list_backups(&sym_dir, None).is_err());
        }

        // Corrupt snapshot and tampered checksum must be rejected by verify & restore.
        let dest = root.path().join("backups");
        let created = create_backup(&db_path, &dest, BackupOptions::default()).unwrap();
        let corrupt = dest.join("corrupt.db");
        std::fs::write(&corrupt, b"not a sqlite database").unwrap();
        assert!(verify_backup(&corrupt).is_err());
        assert!(restore_backup(&db_path, &corrupt, &dest, None).is_err());

        // Tampering with sidecar checksum triggers verification error.
        let mut tampered_meta = created.entry.metadata.clone();
        tampered_meta.sha256 = Some("0".repeat(64));
        write_json_atomic(&created.entry.metadata_path, &tampered_meta).unwrap();
        assert!(verify_backup(&created.entry.path).is_err());
    }

    #[test]
    fn verified_restore_creates_pre_restore_safety_backup_and_rolls_back_on_failure() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("suzaku.db");
        let dest = root.path().join("backups");

        // Initial state: 1 item ("v1"), take backup.
        {
            let db = PhoenixDb::open(&db_path).unwrap();
            seed_item(&db, 1, "v1");
        }
        let v1_backup = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::Manual,
                retention_count: Some(14),
                now_ms: Some(1_700_000_000_000),
            },
        )
        .unwrap();

        // Advance live DB to 2 items ("v1", "v2").
        {
            let db = PhoenixDb::open(&db_path).unwrap();
            seed_item(&db, 2, "v2");
        }

        // While live DB is open, restore must fail closed with Busy and leave live DB untouched.
        {
            let _held = PhoenixDb::open(&db_path).unwrap();
            let err = restore_backup(&db_path, &v1_backup.entry.path, &dest, None).unwrap_err();
            assert!(
                matches!(err, LayoutError::Busy(_)),
                "expected Busy, got {err}"
            );
        }
        assert_eq!(item_names(&db_path), vec!["v1", "v2"]);

        // Simulate failure right before replacing live DB: live DB must remain untouched ("v1", "v2").
        let mut abort_hook = |_staged: &Path| -> Result<(), LayoutError> {
            Err(LayoutError::Verify("injected failure before swap".into()))
        };
        assert!(
            restore_backup_with_hook(
                &db_path,
                &v1_backup.entry.path,
                &dest,
                Some(&mut abort_hook)
            )
            .is_err()
        );
        assert_eq!(item_names(&db_path), vec!["v1", "v2"]);

        // Real restore succeeds, creates a PreRestore safety backup holding ("v1", "v2"), and
        // replaces the live DB with ("v1").
        let restored = restore_backup(&db_path, &v1_backup.entry.path, &dest, None).unwrap();
        assert_eq!(restored.item_count, 1);
        assert_eq!(
            restored.pre_restore_backup.metadata.reason,
            BackupReason::PreRestore
        );
        assert_eq!(restored.pre_restore_backup.metadata.item_count, 2);
        assert_eq!(item_names(&db_path), vec!["v1"]);
        assert_eq!(
            item_names(&restored.pre_restore_backup.path),
            vec!["v1", "v2"]
        );
    }

    #[test]
    fn restore_on_portable_library_promotes_catalog_epoch_without_touching_handoff_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let lib_root = temp.path().join("Studio.library");
        std::fs::create_dir_all(lib_root.join("images")).unwrap();
        std::fs::write(lib_root.join("metadata.json"), b"{}").unwrap();
        let user_dir = temp.path().join("user");
        std::fs::create_dir_all(&user_dir).unwrap();
        let local_db = user_dir.join("suzaku.db");
        {
            let db = PhoenixDb::open(&local_db).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_meta(key, value) VALUES('library_root', ?1)",
                    [lib_root.to_string_lossy().as_ref()],
                )
                .unwrap();
            seed_item(&db, 1, "portable-v1");
        }
        let (layout, _) =
            crate::layout::prepare_with(&local_db, Some(&user_dir), Some(false), &mut |_| {})
                .unwrap();
        assert!(layout.portable && !layout.db_in_library);
        crate::layout::write_snapshot(&layout.db_path, &layout.snapshot_path()).unwrap();
        let handoff_before = std::fs::read(layout.snapshot_path()).unwrap();

        let backup_dir =
            default_backup_dir(&user_dir, &layout.db_path, layout.library_root.as_deref());
        let backup = create_backup(&layout.db_path, &backup_dir, BackupOptions::default()).unwrap();
        {
            let db = PhoenixDb::open(&layout.db_path).unwrap();
            seed_item(&db, 2, "portable-v2");
        }

        let report = restore_backup(
            &layout.db_path,
            &backup.entry.path,
            &backup_dir,
            Some(&user_dir),
        )
        .unwrap();
        assert!(
            report.catalog_epoch.is_some(),
            "portable restore must promote catalog_epoch"
        );
        let manifest = checked_manifest(&lib_root).unwrap().unwrap();
        assert_eq!(manifest.catalog_epoch, report.catalog_epoch);
        assert_eq!(item_names(&layout.db_path), vec!["portable-v1"]);
        // Handoff snapshot stays untouched by versioned backups.
        assert_eq!(
            std::fs::read(layout.snapshot_path()).unwrap(),
            handoff_before
        );
    }

    #[test]
    fn scheduled_due_check_and_daily_pre_ai_deduplicate_cleanly() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("suzaku.db");
        let dest = root.path().join("backups");
        let db = PhoenixDb::open(&db_path).unwrap();
        seed_item(&db, 1, "a");

        let day1 = 1_767_052_800_000i64; // 2025-12-30 00:00:00 UTC
        let first =
            run_scheduled_backup_if_due(&db_path, &dest, BackupCadence::Daily, 14, day1).unwrap();
        assert!(first.is_some());
        // 12 hours later: still within 24h daily cadence -> skipped.
        let skipped = run_scheduled_backup_if_due(
            &db_path,
            &dest,
            BackupCadence::Daily,
            14,
            day1 + 12 * 3600 * 1000,
        )
        .unwrap();
        assert!(skipped.is_none());
        // 24 hours later: due again.
        let second =
            run_scheduled_backup_if_due(&db_path, &dest, BackupCadence::Daily, 14, day1 + DAY_MS)
                .unwrap();
        assert!(second.is_some());

        // Pre-AI: first call on day1 creates one; second call same UTC day skips; next UTC day creates one.
        let ai1 = ensure_pre_ai_backup_for_day(&db_path, &dest, 14, day1 + 1000).unwrap();
        assert!(ai1.is_some());
        let ai2 = ensure_pre_ai_backup_for_day(&db_path, &dest, 14, day1 + 3600 * 1000).unwrap();
        assert!(ai2.is_none());
        let ai3 = ensure_pre_ai_backup_for_day(&db_path, &dest, 14, day1 + DAY_MS + 1000).unwrap();
        assert!(ai3.is_some());
    }

    #[test]
    fn backup_prefs_parse_is_backwards_compatible_and_fails_closed() {
        assert_eq!(
            parse_backup_prefs_str("{}").unwrap(),
            BackupPrefs::default()
        );
        let parsed = parse_backup_prefs_str(
            r#"{"dark": true, "backup": {"backup_enabled": true, "cadence": "Weekly", "retention_count": 30, "pre_ai_backup_enabled": false, "destination": "/tmp/bk"}}"#,
        )
        .unwrap();
        assert!(parsed.backup_enabled);
        assert_eq!(parsed.cadence, BackupCadence::Weekly);
        assert_eq!(parsed.retention_count, 30);
        assert!(!parsed.pre_ai_backup_enabled);
        assert_eq!(parsed.destination, "/tmp/bk");

        // Corrupt JSON or wrong type fails closed.
        assert!(parse_backup_prefs_str("not json").is_err());
        assert!(parse_backup_prefs_str(r#"{"backup": "wrong"}"#).is_err());
    }

    #[test]
    fn restore_rejects_cross_library_backups_with_or_without_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let backups = temp.path().join("backups");

        // 1. Two unlinked databases: sidecar library_id mismatch must be rejected without modifying B.
        let db_a = temp.path().join("a").join("suzaku.db");
        let db_b = temp.path().join("b").join("suzaku.db");
        std::fs::create_dir_all(db_a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(db_b.parent().unwrap()).unwrap();
        {
            let a = PhoenixDb::open(&db_a).unwrap();
            seed_item(&a, 1, "from-a");
            let b = PhoenixDb::open(&db_b).unwrap();
            seed_item(&b, 1, "from-b");
        }
        let bk_a = create_backup(&db_a, &backups, BackupOptions::default()).unwrap();
        let err = restore_backup(&db_b, &bk_a.entry.path, &backups, None).unwrap_err();
        assert!(
            err.to_string().contains("different library"),
            "unexpected error: {err}"
        );
        assert_eq!(item_names(&db_b), vec!["from-b"]);

        // 2. Two adopted libraries: even WITHOUT a sidecar JSON, mismatched library_root fails closed.
        let lib_a = temp.path().join("Alpha.library");
        let lib_b = temp.path().join("Beta.library");
        for root in [&lib_a, &lib_b] {
            std::fs::create_dir_all(root.join("images")).unwrap();
            std::fs::write(root.join("metadata.json"), b"{}").unwrap();
        }
        let adopted_a = temp.path().join("adopted-a").join("suzaku.db");
        let adopted_b = temp.path().join("adopted-b").join("suzaku.db");
        std::fs::create_dir_all(adopted_a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(adopted_b.parent().unwrap()).unwrap();
        {
            let a = PhoenixDb::open(&adopted_a).unwrap();
            a.conn()
                .execute(
                    "INSERT INTO schema_meta(key, value) VALUES('library_root', ?1)",
                    [lib_a.to_string_lossy().as_ref()],
                )
                .unwrap();
            seed_item(&a, 1, "adopted-a-item");

            let b = PhoenixDb::open(&adopted_b).unwrap();
            b.conn()
                .execute(
                    "INSERT INTO schema_meta(key, value) VALUES('library_root', ?1)",
                    [lib_b.to_string_lossy().as_ref()],
                )
                .unwrap();
            seed_item(&b, 1, "adopted-b-item");
        }
        let bk_adopted_a = create_backup(&adopted_a, &backups, BackupOptions::default()).unwrap();
        // Remove the sidecar to verify catalog_info library_root matching still rejects cross-library restore.
        std::fs::remove_file(&bk_adopted_a.entry.metadata_path).unwrap();
        let err = restore_backup(&adopted_b, &bk_adopted_a.entry.path, &backups, None).unwrap_err();
        assert!(
            err.to_string().contains("library root"),
            "unexpected error: {err}"
        );
        assert_eq!(item_names(&adopted_b), vec!["adopted-b-item"]);

        // Adopted backup cannot overwrite an unlinked DB either.
        let err = restore_backup(&db_b, &bk_adopted_a.entry.path, &backups, None).unwrap_err();
        assert!(
            err.to_string().contains("adopted library"),
            "unexpected error: {err}"
        );
        assert_eq!(item_names(&db_b), vec!["from-b"]);

        // 3. Two portable libraries: restoring portable A's backup over portable B fails closed.
        let user_dir = temp.path().join("user");
        std::fs::create_dir_all(&user_dir).unwrap();
        let (port_a, _) =
            crate::layout::prepare_with(&adopted_a, Some(&user_dir), Some(true), &mut |_| {})
                .unwrap();
        let (port_b, _) =
            crate::layout::prepare_with(&adopted_b, Some(&user_dir), Some(true), &mut |_| {})
                .unwrap();
        let bk_port_a = create_backup(&port_a.db_path, &backups, BackupOptions::default()).unwrap();
        assert!(
            restore_backup(
                &port_b.db_path,
                &bk_port_a.entry.path,
                &backups,
                Some(&user_dir)
            )
            .is_err()
        );
        assert_eq!(item_names(&port_b.db_path), vec!["adopted-b-item"]);
    }

    #[test]
    fn destination_inside_adopted_library_is_rejected_without_creating_directory() {
        let temp = tempfile::tempdir().unwrap();
        let lib_root = temp.path().join("Gallery.library");
        std::fs::create_dir_all(lib_root.join("images")).unwrap();
        std::fs::write(lib_root.join("metadata.json"), b"{}").unwrap();
        let db_dir = temp.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("suzaku.db");
        {
            let db = PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_meta(key, value) VALUES('library_root', ?1)",
                    [lib_root.to_string_lossy().as_ref()],
                )
                .unwrap();
            seed_item(&db, 1, "art");
        }

        let forbidden_new_dir = lib_root.join("new_backups_dir");
        assert!(!forbidden_new_dir.exists());
        assert!(create_backup(&db_path, &forbidden_new_dir, BackupOptions::default()).is_err());
        assert!(
            !forbidden_new_dir.exists(),
            "containment check must fail BEFORE create_dir_all creates an empty directory inside the library"
        );
    }

    #[test]
    fn crafted_sidecar_filename_mismatch_is_ignored_and_never_pruned() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("suzaku.db");
        let dest = root.path().join("backups");
        let db = PhoenixDb::open(&db_path).unwrap();
        seed_item(&db, 1, "item");

        let real = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::Scheduled,
                retention_count: Some(1),
                now_ms: Some(1_700_000_100_000),
            },
        )
        .unwrap();

        // Plant an unrelated file and a crafted older sidecar pointing its filename at it.
        let unrelated = dest.join("important-unrelated.txt");
        std::fs::write(&unrelated, b"keep me").unwrap();
        let mut crafted = real.entry.metadata.clone();
        crafted.id = "backup-20200101-000000-000-scheduled".into();
        crafted.filename = "important-unrelated.txt".into();
        crafted.created_at_ms = 1_577_836_800_000;
        let crafted_meta_path = dest.join("backup-20200101-000000-000-scheduled.json");
        write_json_atomic(&crafted_meta_path, &crafted).unwrap();

        // Listing must ignore the crafted sidecar.
        let listed = list_backups(&dest, Some(&real.entry.metadata.library_id)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].metadata.id, real.entry.metadata.id);

        // Creating a newer backup with keep=1 prunes the older real backup but NEVER deletes the unrelated file.
        let newer = create_backup(
            &db_path,
            &dest,
            BackupOptions {
                reason: BackupReason::Scheduled,
                retention_count: Some(1),
                now_ms: Some(1_700_000_200_000),
            },
        )
        .unwrap();
        assert!(newer.entry.path.exists());
        assert!(
            unrelated.exists(),
            "retention pruning must never delete an unrelated file referenced by a crafted sidecar"
        );
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep me");
    }
}
