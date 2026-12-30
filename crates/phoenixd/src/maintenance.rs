//! Periodic housekeeping: the 30-day trash auto-purge (D23), the 90-day `op_log` prune (D17),
//! watermark-safe tombstone retention pruning, incremental SQLite compaction, and `PRAGMA optimize`.
//!
//! [`run_retention`] does one pass and is what tests drive; [`run_retention_loop`] is the
//! daemon's background task (first pass shortly after startup, then every few hours). Each pass
//! runs on the blocking pool and holds the database mutex only for the short SQL work, so it
//! never stalls request handling for long.

use std::path::{Path, PathBuf};
use std::time::Duration;

use phoenix_core::{PhoenixError, Result, now_ms};
use phoenix_db::items::ItemRepository;
use phoenix_db::maintenance::{
    DEFAULT_INCREMENTAL_VACUUM_PAGES, TombstonePruneOptions, TombstonePruneReport,
    VacuumTransition, VacuumTransitionOptions, ensure_incremental_auto_vacuum, incremental_vacuum,
    optimize_connection, prune_tombstones,
};
use phoenix_db::op_log::OpLogRepository;
use rusqlite::OptionalExtension;

use crate::api::LIBRARY_ROOT_META_KEY;
use crate::state::DaemonState;

/// Days an item stays in the trash before it is deleted for good. `0` disables the purge.
pub const TRASH_RETENTION_ENV: &str = "SUZAKUD_TRASH_RETENTION_DAYS";
const LEGACY_TRASH_RETENTION_ENV: &str = "PHOENIXD_TRASH_RETENTION_DAYS";
/// Days `op_log` entries (undo history) are kept. `0` disables the prune.
pub const OP_LOG_RETENTION_ENV: &str = "SUZAKUD_OP_LOG_RETENTION_DAYS";
const LEGACY_OP_LOG_RETENTION_ENV: &str = "PHOENIXD_OP_LOG_RETENTION_DAYS";
/// Days deletion tombstones (`deleted_items` / `eagle_deleted_versions`) are kept past sync
/// watermarks. `0` disables automatic tombstone pruning.
pub const TOMBSTONE_RETENTION_ENV: &str = "SUZAKUD_TOMBSTONE_RETENTION_DAYS";
const LEGACY_TOMBSTONE_RETENTION_ENV: &str = "PHOENIXD_TOMBSTONE_RETENTION_DAYS";

pub const DEFAULT_TRASH_RETENTION_DAYS: u32 = 30;
pub const DEFAULT_OP_LOG_RETENTION_DAYS: u32 = 90;
pub const DEFAULT_TOMBSTONE_RETENTION_DAYS: u32 = 90;

/// Delay before the first pass, so startup and the first requests are never competing with it.
pub const FIRST_PASS_DELAY: Duration = Duration::from_secs(60);
/// Time between passes.
pub const PASS_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// How long trashed items, undo history, and deletion tombstones are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// `0` = never purge the trash automatically.
    pub trash_days: u32,
    /// `0` = never prune the op log automatically.
    pub op_log_days: u32,
    /// `0` = never prune deletion tombstones automatically.
    pub tombstone_days: u32,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            trash_days: DEFAULT_TRASH_RETENTION_DAYS,
            op_log_days: DEFAULT_OP_LOG_RETENTION_DAYS,
            tombstone_days: DEFAULT_TOMBSTONE_RETENTION_DAYS,
        }
    }
}

impl RetentionPolicy {
    /// Reads [`TRASH_RETENTION_ENV`], [`OP_LOG_RETENTION_ENV`], and [`TOMBSTONE_RETENTION_ENV`];
    /// unset or unparsable values keep the defaults.
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let days = |key: &str, default: u32| {
            lookup(key)
                .and_then(|raw| raw.trim().parse::<u32>().ok())
                .unwrap_or(default)
        };
        Self {
            trash_days: days(
                TRASH_RETENTION_ENV,
                days(LEGACY_TRASH_RETENTION_ENV, DEFAULT_TRASH_RETENTION_DAYS),
            ),
            op_log_days: days(
                OP_LOG_RETENTION_ENV,
                days(LEGACY_OP_LOG_RETENTION_ENV, DEFAULT_OP_LOG_RETENTION_DAYS),
            ),
            tombstone_days: days(
                TOMBSTONE_RETENTION_ENV,
                days(
                    LEGACY_TOMBSTONE_RETENTION_ENV,
                    DEFAULT_TOMBSTONE_RETENTION_DAYS,
                ),
            ),
        }
    }
}

/// What one pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionReport {
    /// Trashed item rows deleted.
    pub trash_purged: u64,
    /// `<data_dir>/uploads/<id>.info` directories removed with them.
    pub upload_dirs_removed: usize,
    /// `op_log` entries pruned.
    pub op_log_pruned: u64,
    /// `deleted_items` tombstone rows pruned past watermarks.
    pub tombstones_pruned: u64,
    /// `eagle_deleted_versions` rows pruned past watermarks.
    pub eagle_deleted_versions_pruned: u64,
    /// SQLite pages reclaimed by vacuum / incremental vacuum.
    pub pages_reclaimed: u64,
}

/// One housekeeping pass at `now_ms`.
///
/// Items trashed at or before `now - trash_days` are deleted (one `BEGIN IMMEDIATE`
/// transaction, so an item restored by another process at the same moment is never both kept
/// and stripped of its files). Their copies under `<data_dir>/uploads/` are removed afterwards,
/// exactly like the desktop's Empty Trash; files inside an adopted Eagle library are never
/// touched. `op_log` entries older than `now - op_log_days` are pruned.
pub fn run_retention(
    state: &DaemonState,
    policy: RetentionPolicy,
    now_ms: i64,
) -> Result<RetentionReport> {
    let mut report = RetentionReport::default();
    let mut purged_eagle_ids = Vec::new();
    let mut library_root = None;
    let mut op_log_result: Result<u64> = Ok(0);
    let mut tombstone_result: Result<TombstonePruneReport> = Ok(TombstonePruneReport::default());
    let eagle_sync_back_ms = state
        .uploads_parent()
        .and_then(phoenix_eagle::sync_back::last_sync_ms);
    {
        let mut db = state
            .db
            .lock()
            .map_err(|_| PhoenixError::Storage("database lock poisoned".into()))?;
        // Read-Only Mode: old trash stays until a later pass finds the mode off.
        if policy.trash_days > 0 && !crate::api::read_only_mode(state) {
            let cutoff = now_ms.saturating_sub(i64::from(policy.trash_days) * DAY_MS);
            let storage = |e: rusqlite::Error| PhoenixError::Storage(format!("trash purge: {e}"));
            // Read library_root before purging and propagate SQLite errors so the adopted Eagle
            // library containment guard can never be silently disabled.
            library_root = db
                .conn()
                .query_row(
                    "SELECT value FROM schema_meta WHERE key = ?1",
                    [LIBRARY_ROOT_META_KEY],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(storage)?
                .map(PathBuf::from);
            db.conn()
                .execute_batch("BEGIN IMMEDIATE")
                .map_err(storage)?;
            let purged = (|| -> Result<(Vec<String>, u64)> {
                let ids = db
                    .conn()
                    .prepare(&format!(
                        "SELECT eagle_id FROM items
                         WHERE trashed_at_ms IS NOT NULL AND trashed_at_ms <= ?1
                           AND {}",
                        phoenix_db::items::PURGEABLE_TRASH_SQL
                    ))
                    .and_then(|mut stmt| {
                        stmt.query_map([cutoff], |row| row.get::<_, String>(0))?
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .map_err(storage)?;
                let deleted = db.purge_expired_trash(cutoff)?;
                Ok((ids, deleted))
            })();
            match purged {
                Ok((ids, deleted)) => {
                    // Never leave the daemon's only writer connection inside a transaction.
                    if let Err(error) = db.conn().execute_batch("COMMIT") {
                        let _ = db.conn().execute_batch("ROLLBACK");
                        return Err(storage(error));
                    }
                    purged_eagle_ids = ids;
                    report.trash_purged = deleted;
                }
                Err(error) => {
                    let _ = db.conn().execute_batch("ROLLBACK");
                    return Err(error);
                }
            }
            if report.trash_purged > 0 {
                state.invalidate_index(&db);
            }
        }
        if policy.op_log_days > 0 {
            let cutoff = now_ms.saturating_sub(i64::from(policy.op_log_days) * DAY_MS);
            op_log_result = db.prune_op_log_before(cutoff);
        }
        if policy.tombstone_days > 0 {
            let cutoff = now_ms.saturating_sub(i64::from(policy.tombstone_days) * DAY_MS);
            tombstone_result = prune_tombstones(
                db.conn_mut(),
                TombstonePruneOptions {
                    cutoff_ms: cutoff,
                    eagle_sync_back_ms,
                    client_sync_watermark_ms: None,
                },
            );
        }

        // Guarded one-time VACUUM transition (no-op once INCREMENTAL), bounded incremental
        // reclamation, and bounded `PRAGMA optimize`. Best-effort so transient lock contention
        // never aborts retention or masks a committed purge.
        match ensure_incremental_auto_vacuum(db.conn(), VacuumTransitionOptions::for_maintenance())
        {
            Ok(VacuumTransition::Vacuumed {
                pages_before,
                pages_after,
                ..
            }) => {
                report.pages_reclaimed = report
                    .pages_reclaimed
                    .saturating_add(pages_before.saturating_sub(pages_after));
            }
            Ok(VacuumTransition::AlreadyIncremental | VacuumTransition::EnabledOnEmpty) => {}
            Ok(deferred) => {
                tracing::debug!(?deferred, "deferred incremental auto_vacuum transition");
            }
            Err(error) => {
                tracing::warn!(%error, "incremental auto_vacuum transition failed; retrying later");
            }
        }
        match incremental_vacuum(db.conn(), DEFAULT_INCREMENTAL_VACUUM_PAGES) {
            Ok(compaction) => {
                report.pages_reclaimed = report
                    .pages_reclaimed
                    .saturating_add(compaction.pages_reclaimed);
            }
            Err(error) => {
                tracing::warn!(%error, "incremental vacuum failed; retrying later");
            }
        }
        if let Err(error) = optimize_connection(db.conn()) {
            tracing::warn!(%error, "PRAGMA optimize failed; retrying later");
        }
    }

    // File removal happens without the database lock and still runs even if op_log pruning
    // failed so committed trash purges never orphan upload directories.
    if let Some(data_dir) = state.uploads_parent()
        && !purged_eagle_ids.is_empty()
    {
        let uploads = data_dir.join("uploads");
        report.upload_dirs_removed =
            remove_upload_dirs(&uploads, library_root.as_deref(), &purged_eagle_ids);
    }
    report.op_log_pruned = op_log_result?;
    let tombstones = tombstone_result?;
    report.tombstones_pruned = tombstones.deleted_items_pruned;
    report.eagle_deleted_versions_pruned = tombstones.eagle_deleted_versions_pruned;
    Ok(report)
}

/// Removes `<uploads>/<eagle_id>.info` for each id, refusing anything that is not a real
/// directory strictly inside the canonical uploads directory, and refusing everything when the
/// uploads directory lies inside the adopted Eagle library.
pub(crate) fn remove_upload_dirs(
    uploads: &Path,
    library_root: Option<&Path>,
    eagle_ids: &[String],
) -> usize {
    let Ok(uploads) = uploads.canonicalize() else {
        return 0;
    };
    if !phoenix_db::layout::uploads_allowed(&uploads, library_root) {
        return 0;
    }
    let mut removed = 0;
    for eagle_id in eagle_ids {
        let plain = !eagle_id.is_empty()
            && eagle_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !plain {
            continue;
        }
        let info = uploads.join(format!("{eagle_id}.info"));
        let Ok(meta) = std::fs::symlink_metadata(&info) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Ok(canonical) = info.canonicalize() else {
            continue;
        };
        if canonical == uploads || !canonical.starts_with(&uploads) {
            continue;
        }
        if std::fs::remove_dir_all(&canonical).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The daemon's housekeeping task: waits `first_delay`, then runs [`run_retention`] on the
/// blocking pool every `interval` until `quit` turns `true`. Failures are logged and retried on
/// the next pass.
pub async fn run_retention_loop(
    state: DaemonState,
    policy: RetentionPolicy,
    first_delay: Duration,
    interval: Duration,
    mut quit: tokio::sync::watch::Receiver<bool>,
) {
    if policy.trash_days == 0 && policy.op_log_days == 0 && policy.tombstone_days == 0 {
        tracing::info!(
            "trash purge, op-log prune, and tombstone prune are disabled; keeping periodic SQLite compaction active"
        );
    }
    let mut delay = first_delay;
    loop {
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            changed = quit.changed() => {
                if changed.is_err() || *quit.borrow() {
                    return;
                }
                continue;
            }
        }
        if *quit.borrow() {
            return;
        }
        delay = interval;
        let pass_state = state.clone();
        match tokio::task::spawn_blocking(move || run_retention(&pass_state, policy, now_ms()))
            .await
        {
            Ok(Ok(report)) => {
                if report != RetentionReport::default() {
                    tracing::info!(
                        trash_purged = report.trash_purged,
                        upload_dirs_removed = report.upload_dirs_removed,
                        op_log_pruned = report.op_log_pruned,
                        tombstones_pruned = report.tombstones_pruned,
                        eagle_deleted_versions_pruned = report.eagle_deleted_versions_pruned,
                        pages_reclaimed = report.pages_reclaimed,
                        "retention pass finished"
                    );
                }
            }
            Ok(Err(error)) => tracing::warn!(%error, "retention pass failed; retrying later"),
            Err(error) => tracing::warn!(%error, "retention worker failed; retrying later"),
        }
    }
}

/// The server owns the schedule for its catalog. An unattached desktop
/// window can take over when the server exits or follows another library.
pub async fn run_snapshot_loop(
    layout: phoenix_db::layout::Layout,
    interval: Duration,
    mut quit: tokio::sync::watch::Receiver<bool>,
) {
    use phoenix_db::layout::SnapshotSchedule;
    if !layout.portable || layout.db_in_library {
        return;
    }
    let mut owner = None;
    let mut delay = FIRST_PASS_DELAY.min(interval);
    while !*quit.borrow() {
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            changed = quit.changed() => {
                if changed.is_err() || *quit.borrow() {
                    return;
                }
                continue;
            }
        }
        if *quit.borrow() {
            return;
        }
        delay = interval;
        let current = layout.clone();
        let result = tokio::task::spawn_blocking(move || {
            let schedule = match owner {
                Some(owner) => Some(owner),
                None => match SnapshotSchedule::claim(&current) {
                    Ok(owner) => owner,
                    Err(e) => return (None, Err(e)),
                },
            };
            let written = schedule
                .as_ref()
                .map_or(Ok(false), SnapshotSchedule::run_if_due);
            (schedule, written)
        })
        .await;
        owner = match result {
            Ok((owner, result)) => {
                match result {
                    Ok(true) => tracing::info!("wrote the library database snapshot"),
                    Ok(false) => {}
                    Err(error) => tracing::warn!(%error, "library snapshot failed, retrying later"),
                }
                owner
            }
            Err(error) => {
                tracing::warn!(%error, "snapshot worker failed, retrying later");
                None
            }
        };
    }
}

fn read_daemon_backup_prefs(state: &DaemonState) -> Option<phoenix_db::layout::BackupPrefs> {
    let settings_path = state.mcp_settings.as_deref()?;
    match phoenix_db::layout::read_backup_prefs(settings_path) {
        Ok(prefs) => Some(prefs),
        Err(error) => {
            tracing::warn!(
                %error,
                path = %settings_path.display(),
                "ignoring automatic backups because desktop_settings.json could not be trusted"
            );
            None
        }
    }
}

/// Runs one scheduled versioned backup check for `state` at `now_ms`.
///
/// Respects the shared `"backup"` policy in `desktop_settings.json`, checks the configured
/// `Daily` / `Weekly` cadence since the last `Scheduled` snapshot, verifies `PRAGMA quick_check`,
/// and prunes expired snapshots only after verified persistence.
pub fn run_scheduled_backup_pass(
    state: &DaemonState,
    now_ms: i64,
) -> Result<Option<phoenix_db::layout::BackupReport>> {
    let Some(db_path) = state.db_path.as_deref() else {
        return Ok(None);
    };
    let Some(prefs) = read_daemon_backup_prefs(state) else {
        return Ok(None);
    };
    if !prefs.backup_enabled {
        return Ok(None);
    }
    let library_root = phoenix_db::layout::read_library_root(db_path);
    let dest_dir = phoenix_db::layout::resolve_backup_dir(
        &prefs,
        state.backup_base_dir().as_deref(),
        db_path,
        library_root.as_deref(),
    )
    .map_err(|e| PhoenixError::Storage(e.to_string()))?;

    phoenix_db::layout::run_scheduled_backup_if_due(
        db_path,
        &dest_dir,
        prefs.cadence,
        prefs.effective_retention_count(),
        now_ms,
    )
    .map_err(|e| PhoenixError::Storage(e.to_string()))
}

/// Background daemon loop running scheduled versioned SQLite backups alongside `run_retention_loop`.
pub async fn run_backup_loop(
    state: DaemonState,
    interval: Duration,
    mut quit: tokio::sync::watch::Receiver<bool>,
) {
    if state.db_path.is_none() {
        return;
    }
    let mut delay = FIRST_PASS_DELAY.min(interval);
    while !*quit.borrow() {
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            changed = quit.changed() => {
                if changed.is_err() || *quit.borrow() {
                    return;
                }
                continue;
            }
        }
        if *quit.borrow() {
            return;
        }
        delay = interval;
        let pass_state = state.clone();
        match tokio::task::spawn_blocking(move || run_scheduled_backup_pass(&pass_state, now_ms()))
            .await
        {
            Ok(Ok(Some(report))) => tracing::info!(
                backup = %report.entry.path.display(),
                items = report.entry.metadata.item_count,
                pruned = report.pruned.len(),
                "wrote scheduled library backup"
            ),
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "scheduled library backup failed, retrying later");
            }
            Err(error) => {
                tracing::warn!(%error, "scheduled library backup worker failed, retrying later");
            }
        }
    }
}

/// Ensures one verified `PreAi` backup exists for the UTC calendar day of `now_ms` before an
/// MCP or assistant mutation runs.
///
/// Tracks the confirmed day in memory so subsequent mutations on the same day incur zero disk
/// I/O, and checks existing `PreAi` snapshots on disk after daemon restarts so restarts never
/// create duplicate same-day checkpoints.
pub fn ensure_daily_pre_ai_backup(
    state: &DaemonState,
    now_ms: i64,
) -> Result<Option<phoenix_db::layout::BackupReport>> {
    let Some(db_path) = state.db_path.as_deref() else {
        return Ok(None);
    };
    let Some(prefs) = read_daemon_backup_prefs(state) else {
        return Ok(None);
    };
    if !prefs.pre_ai_backup_enabled {
        return Ok(None);
    }
    let today = phoenix_core::time::utc_day_key(now_ms);
    let mut day_guard = state
        .pre_ai_backup_day
        .lock()
        .map_err(|_| PhoenixError::Storage("pre-AI backup lock poisoned".into()))?;
    if day_guard.as_deref() == Some(today.as_str()) {
        return Ok(None);
    }
    let library_root = phoenix_db::layout::read_library_root(db_path);
    let dest_dir = phoenix_db::layout::resolve_backup_dir(
        &prefs,
        state.backup_base_dir().as_deref(),
        db_path,
        library_root.as_deref(),
    )
    .map_err(|e| PhoenixError::Storage(e.to_string()))?;

    let report = phoenix_db::layout::ensure_pre_ai_backup_for_day(
        db_path,
        &dest_dir,
        prefs.effective_retention_count(),
        now_ms,
    )
    .map_err(|e| PhoenixError::Storage(e.to_string()))?;
    *day_guard = Some(today);
    Ok(report)
}

/// Best-effort pre-AI checkpoint hook called before mutating MCP tools and assistant ChangeSet
/// applies. Logs warnings if the backup destination is unavailable without wedging mutations.
pub(crate) fn maybe_create_pre_ai_backup(state: &DaemonState) {
    match ensure_daily_pre_ai_backup(state, now_ms()) {
        Ok(Some(report)) => tracing::info!(
            backup = %report.entry.path.display(),
            items = report.entry.metadata.item_count,
            "saved daily pre-AI backup checkpoint"
        ),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(%error, "could not create daily pre-AI backup checkpoint");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{ContentRating, EagleId, Item, ItemId, MediaKind};

    fn item(id: u32, trashed_at_ms: Option<i64>) -> Item {
        Item {
            id: ItemId(id),
            eagle_id: EagleId(format!("SZTEST{id:07}")),
            name: format!("item{id}"),
            ext: "jpg".into(),
            kind: MediaKind::Image,
            size_bytes: 1,
            width: 1,
            height: 1,
            duration_ms: None,
            created_at_ms: 1,
            modified_at_ms: 1,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: false,
            trashed_at_ms,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: Vec::new(),
            tags: Vec::new(),
            palettes: Vec::new(),
            eagle_extra_json: None,
        }
    }

    fn count(state: &DaemonState, sql: &str) -> i64 {
        state
            .db
            .lock()
            .unwrap()
            .conn()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn policy_reads_env_style_overrides_and_keeps_defaults() {
        assert_eq!(
            RetentionPolicy::from_lookup(|_| None),
            RetentionPolicy::default()
        );
        let policy = RetentionPolicy::from_lookup(|key| match key {
            TRASH_RETENTION_ENV => Some(" 7 ".into()),
            OP_LOG_RETENTION_ENV => Some("nope".into()),
            TOMBSTONE_RETENTION_ENV => Some("45".into()),
            _ => None,
        });
        assert_eq!(policy.trash_days, 7);
        assert_eq!(policy.op_log_days, DEFAULT_OP_LOG_RETENTION_DAYS);
        assert_eq!(policy.tombstone_days, 45);
    }

    #[test]
    fn purges_only_expired_trash_and_its_upload_copies_and_prunes_old_op_log() {
        let data = tempfile::tempdir().unwrap();
        let state = DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(data.path());
        let now = 1_000 * DAY_MS;
        {
            let mut db = state.db.lock().unwrap();
            db.upsert_items_batch(&[
                item(1, Some(now - 31 * DAY_MS)), // expired
                item(2, Some(now - 29 * DAY_MS)), // still in the grace period
                item(3, None),                    // active
            ])
            .unwrap();
            db.conn()
                .execute_batch(&format!(
                    "INSERT INTO change_sets (id, summary, actor, created_at_ms, state, ops_json)
                     VALUES (1, 'old', 't', 0, 'applied', '[]'), (2, 'new', 't', 0, 'applied', '[]');
                     INSERT INTO op_log (change_set_id, timestamp_ms, device_id, forward_json, inverse_json)
                     VALUES (1, {old}, 'd', '[]', '[]'), (2, {recent}, 'd', '[]', '[]');",
                    old = now - 91 * DAY_MS,
                    recent = now - 10 * DAY_MS,
                ))
                .unwrap();
        }
        let uploads = data.path().join("uploads");
        for id in [1, 2] {
            let info = uploads.join(format!("SZTEST{id:07}.info"));
            std::fs::create_dir_all(&info).unwrap();
            std::fs::write(info.join(format!("item{id}.jpg")), b"x").unwrap();
        }
        let epoch_before = state.current_epoch();

        // Read-Only Mode keeps even expired trash.
        let settings = data.path().join("settings.json");
        std::fs::write(&settings, r#"{ "read_only_mode": true }"#).unwrap();
        let read_only = state.clone().with_mcp_settings(settings);
        let policy = RetentionPolicy {
            op_log_days: 0,
            tombstone_days: 0,
            ..RetentionPolicy::default()
        };
        let kept = run_retention(&read_only, policy, now).unwrap();
        assert_eq!(kept.trash_purged, 0);
        assert_eq!(count(&state, "SELECT COUNT(*) FROM items"), 3);
        assert!(uploads.join("SZTEST0000001.info").exists());

        let report = run_retention(&state, RetentionPolicy::default(), now).unwrap();
        assert_eq!(report.trash_purged, 1);
        assert_eq!(report.upload_dirs_removed, 1);
        assert_eq!(report.op_log_pruned, 1);
        assert_eq!(report.tombstones_pruned, 0);
        // The purged item's tombstone is `reimportable = 1`, so its `eagle_deleted_versions` row
        // is not needed by Eagle sync-back and is pruned right away.
        assert_eq!(report.eagle_deleted_versions_pruned, 1);
        assert_eq!(count(&state, "SELECT COUNT(*) FROM items"), 2);
        assert_eq!(count(&state, "SELECT COUNT(*) FROM items WHERE id = 1"), 0);
        assert_eq!(count(&state, "SELECT COUNT(*) FROM op_log"), 1);
        assert_eq!(count(&state, "SELECT COUNT(*) FROM change_sets"), 1);
        assert!(!uploads.join("SZTEST0000001.info").exists());
        assert!(uploads.join("SZTEST0000002.info").exists(), "grace period");
        assert!(state.current_epoch() > epoch_before, "index invalidated");

        // A second pass has nothing to do and does not bump the epoch.
        let epoch = state.current_epoch();
        let again = run_retention(&state, RetentionPolicy::default(), now).unwrap();
        assert_eq!(again, RetentionReport::default());
        assert_eq!(state.current_epoch(), epoch);

        // Disabled policy leaves everything alone even when items have expired.
        let later = now + 60 * DAY_MS;
        let disabled = RetentionPolicy {
            trash_days: 0,
            op_log_days: 0,
            tombstone_days: 0,
        };
        assert_eq!(
            run_retention(&state, disabled, later).unwrap(),
            RetentionReport::default()
        );
        assert_eq!(count(&state, "SELECT COUNT(*) FROM items"), 2);
    }

    #[test]
    fn the_thirty_day_purge_leaves_trash_the_eagle_sync_created() {
        let dir = tempfile::tempdir().unwrap();
        let state = DaemonState::open(&dir.path().join("suzaku.db"))
            .unwrap()
            .with_data_dir(dir.path());
        let now = 2_000_000_000_000i64;
        let expired = now - 40 * DAY_MS;
        {
            let mut db = state.db.lock().unwrap();
            let mut synced = item(1, Some(expired));
            synced.eagle_extra_json = Some(r#"{"lastModified":5}"#.to_string());
            let mut users = item(2, Some(expired));
            users.eagle_extra_json = Some(r#"{"lastModified":5}"#.to_string());
            db.upsert_items_batch(&[synced, users, item(3, Some(expired))])
                .unwrap();
            // Item 1: Eagle's trash mirrored in (no trash edit bit). Item 2: the user's.
            db.conn()
                .execute("UPDATE items SET suzaku_edited = 0", [])
                .unwrap();
            db.conn()
                .execute("UPDATE items SET suzaku_edited = 16 WHERE id = 2", [])
                .unwrap();
        }
        let report = run_retention(&state, RetentionPolicy::default(), now).unwrap();
        assert_eq!(report.trash_purged, 2);
        assert_eq!(
            count(&state, "SELECT COUNT(*) FROM items WHERE id = 1"),
            1,
            "the sync's trash is never purged"
        );
    }

    #[test]
    fn never_removes_files_when_uploads_lie_inside_the_eagle_library() {
        let library = tempfile::tempdir().unwrap();
        let uploads = library.path().join("uploads");
        let info = uploads.join("SZTEST0000001.info");
        std::fs::create_dir_all(&info).unwrap();
        let ids = vec!["SZTEST0000001".to_string(), "../escape".to_string()];
        assert_eq!(remove_upload_dirs(&uploads, Some(library.path()), &ids), 0);
        assert!(info.exists());
        assert_eq!(remove_upload_dirs(&uploads, None, &ids), 1);
        assert!(!info.exists());
    }

    #[test]
    fn removes_own_uploads_inside_the_librarys_suzaku_folder_but_nothing_else_in_it() {
        let library = tempfile::tempdir().unwrap();
        let own = library.path().join("suzaku/uploads/SZTEST0000001.info");
        let eagles = library.path().join("images/SZTEST0000001.info");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&eagles).unwrap();
        let ids = vec!["SZTEST0000001".to_string()];
        let uploads = library.path().join("suzaku/uploads");
        assert_eq!(remove_upload_dirs(&uploads, Some(library.path()), &ids), 1);
        assert!(!own.exists());
        assert!(eagles.exists(), "Eagle's own item folder is never touched");
        // An uploads folder anywhere else in the library is still refused.
        let stray = library.path().join("images");
        assert_eq!(remove_upload_dirs(&stray, Some(library.path()), &ids), 0);
        assert!(eagles.exists());
    }

    #[test]
    fn committed_trash_purge_still_removes_upload_dirs_when_op_log_prune_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let state = DaemonState::open(&db_path)
            .unwrap()
            .with_data_dir(dir.path());
        let now = 2_000_000_000_000i64;
        let expired = now - 40 * DAY_MS;
        let uploads = dir.path().join("uploads");
        let doomed = uploads.join("SZTEST0000001.info");
        std::fs::create_dir_all(&doomed).unwrap();
        {
            let mut db = state.db.lock().unwrap();
            db.upsert_items_batch(&[item(1, Some(expired))]).unwrap();
            // Force prune_op_log_before to fail after trash purge commits.
            db.conn().execute_batch("DROP TABLE op_log;").unwrap();
        }
        assert!(run_retention(&state, RetentionPolicy::default(), now).is_err());
        assert_eq!(count(&state, "SELECT COUNT(*) FROM items"), 0);
        assert!(
            !doomed.exists(),
            "committed trash purge must still clean up its upload dir even if op_log prune fails"
        );
    }

    #[test]
    fn library_root_read_error_aborts_before_purging_or_deleting_files() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let state = DaemonState::open(&db_path)
            .unwrap()
            .with_data_dir(dir.path());
        let now = 2_000_000_000_000i64;
        let expired = now - 40 * DAY_MS;
        let uploads = dir.path().join("uploads");
        let kept = uploads.join("SZTEST0000001.info");
        std::fs::create_dir_all(&kept).unwrap();
        {
            let mut db = state.db.lock().unwrap();
            db.upsert_items_batch(&[item(1, Some(expired))]).unwrap();
            db.conn().execute_batch("DROP TABLE schema_meta;").unwrap();
        }
        assert!(run_retention(&state, RetentionPolicy::default(), now).is_err());
        assert_eq!(count(&state, "SELECT COUNT(*) FROM items"), 1);
        assert!(
            kept.exists(),
            "must not delete uploads when library_root cannot be verified"
        );
    }

    #[tokio::test]
    async fn snapshot_loop_owns_one_schedule_and_releases_it_on_quit() {
        use phoenix_db::layout::{SnapshotSchedule, prepare_with};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Photos.library");
        std::fs::create_dir_all(root.join("images")).unwrap();
        std::fs::write(root.join("metadata.json"), b"{}").unwrap();
        let path = dir.path().join("local.db");
        let db = phoenix_db::PhoenixDb::open(&path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_meta(key,value) VALUES('library_root', ?1)",
                [root.to_string_lossy().as_ref()],
            )
            .unwrap();
        drop(db);
        let (layout, _) = prepare_with(&path, Some(dir.path()), Some(false), &mut |_| {}).unwrap();
        let (quit_tx, quit_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_snapshot_loop(
            layout.clone(),
            Duration::from_millis(20),
            quit_rx,
        ));
        tokio::time::timeout(Duration::from_secs(15), async {
            while !layout.snapshot_path().is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("initial snapshot");
        assert!(SnapshotSchedule::claim(&layout).unwrap().is_none());
        quit_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(SnapshotSchedule::claim(&layout).unwrap().is_some());
    }

    #[tokio::test]
    async fn loop_runs_after_the_first_delay_and_stops_on_quit() {
        let state = DaemonState::open_in_memory().unwrap();
        {
            let mut db = state.db.lock().unwrap();
            db.upsert_items_batch(&[item(1, Some(0))]).unwrap();
        }
        let (quit_tx, quit_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_retention_loop(
            state.clone(),
            RetentionPolicy::default(),
            Duration::from_millis(300),
            Duration::from_secs(3600),
            quit_rx,
        ));
        let mut purged = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if count(&state, "SELECT COUNT(*) FROM items") == 0 {
                purged = true;
                break;
            }
        }
        assert!(purged, "first pass purged the expired item");
        // Waiting on the long interval, the loop still stops promptly on quit.
        quit_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("loop exits on quit")
            .unwrap();
    }

    #[test]
    fn retention_pass_prunes_tombstones_respecting_eagle_sync_back_and_reclaims_freed_pages() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let state = DaemonState::open(&db_path)
            .unwrap()
            .with_data_dir(dir.path());
        let now = 2_000 * DAY_MS;
        let old = now - 120 * DAY_MS;
        let recent = now - 10 * DAY_MS;

        // Create a real mounted Eagle library directory so disk-absence verification can run.
        let eagle_root = dir.path().join("Photos.library");
        let eagle_images = eagle_root.join("images");
        std::fs::create_dir_all(&eagle_images).unwrap();
        std::fs::write(eagle_root.join("metadata.json"), b"{}").unwrap();
        // Items still present in Eagle's trash keep their `<id>.info` directories on disk.
        std::fs::create_dir_all(eagle_images.join("SYNCED_IN_TRASH.info")).unwrap();
        std::fs::create_dir_all(eagle_images.join("UNSYNCED_OLD.info")).unwrap();
        std::fs::create_dir_all(eagle_images.join("SOFT_IN_TRASH.info")).unwrap();
        // EMPTIED_OLD and RECENT have no `<id>.info` directory on disk.

        // Write an Eagle sync-back watermark in state.json between `old` and `recent`.
        let sync_dir = dir.path().join("eagle-sync");
        std::fs::create_dir_all(&sync_dir).unwrap();
        std::fs::write(
            sync_dir.join("state.json"),
            format!(r#"{{"last_sync_ms": {}}}"#, now - 100 * DAY_MS),
        )
        .unwrap();

        {
            let mut db = state.db.lock().unwrap();
            let filler = "z".repeat(400);
            let mut items_batch = Vec::new();
            for id in 1u32..=300 {
                let mut it = item(id, Some(now - 40 * DAY_MS));
                it.name = format!("trash_{id}_{filler}");
                it.annotation = Some(format!("note_{id}_{filler}"));
                items_batch.push(it);
            }
            // Keep one live top item so max_live_id > tombstone item_ids.
            items_batch.push(item(500, None));
            db.upsert_items_batch(&items_batch).unwrap();

            // Simulate an adopted Eagle library with tombstones covering:
            // - SYNCED_IN_TRASH: hard-deleted, synced back before `last_sync_ms`, still in Eagle's trash
            // - EMPTIED_OLD: hard-deleted, Eagle emptied trash (`images/EMPTIED_OLD.info` absent)
            // - UNSYNCED_OLD: hard-deleted after `last_sync_ms`, still in Eagle
            // - SOFT_IN_TRASH: reimportable=1, old, still in Eagle's trash
            db.conn()
                .execute(
                    "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [eagle_root.to_string_lossy().as_ref()],
                )
                .unwrap();
            db.conn()
                .execute_batch(&format!(
                    "INSERT INTO schema_meta (key, value) VALUES ('eagle_sync_watermark', '{imp}');
                     INSERT INTO deleted_items (eagle_id, item_id, deleted_at_ms, reimportable)
                     VALUES ('SYNCED_IN_TRASH', 10, {old}, 0),
                            ('EMPTIED_OLD', 11, {old}, 0),
                            ('UNSYNCED_OLD', 12, {unsynced}, 0),
                            ('SOFT_IN_TRASH', 13, {old}, 1);
                     INSERT INTO eagle_deleted_versions (eagle_id, item_id, stamp)
                     VALUES ('SYNCED_IN_TRASH', 10, 123),
                            ('EMPTIED_OLD', 11, 234),
                            ('UNSYNCED_OLD', 12, 456);",
                    imp = now - 95 * DAY_MS,
                    unsynced = now - 98 * DAY_MS,
                ))
                .unwrap();
            // Also seed a recent tombstone to confirm retention window keeps it even when absent.
            db.conn()
                .execute(
                    "INSERT INTO deleted_items (eagle_id, item_id, deleted_at_ms, reimportable)
                     VALUES ('RECENT', 14, ?1, 1)",
                    [recent],
                )
                .unwrap();
        }

        let pages_before = {
            let db = state.db.lock().unwrap();
            phoenix_db::maintenance::page_count(db.conn()).unwrap()
        };

        let report = run_retention(&state, RetentionPolicy::default(), now).unwrap();
        assert_eq!(report.trash_purged, 300);
        assert_eq!(
            report.tombstones_pruned, 1,
            "only EMPTIED_OLD (positively absent on disk and older than cutoff) is pruned"
        );
        // SYNCED_IN_TRASH + EMPTIED_OLD plus the 300 just-purged `reimportable = 1` rows.
        assert_eq!(report.eagle_deleted_versions_pruned, 302);
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM eagle_deleted_versions WHERE eagle_id = 'UNSYNCED_OLD'"
            ),
            1,
            "version for unsynced hard deletion must stay"
        );
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM eagle_deleted_versions WHERE eagle_id = 'SYNCED_IN_TRASH'"
            ),
            0,
            "version for synced hard deletion past cutoff and watermark is pruned"
        );
        assert!(
            report.pages_reclaimed > 0,
            "expected incremental_vacuum to reclaim freed pages after purging 300 items"
        );

        let pages_after = {
            let db = state.db.lock().unwrap();
            phoenix_db::maintenance::page_count(db.conn()).unwrap()
        };
        assert!(
            pages_after < pages_before,
            "page_count should drop ({pages_before} -> {pages_after})"
        );
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM deleted_items WHERE eagle_id = 'EMPTIED_OLD'"
            ),
            0
        );
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM deleted_items WHERE eagle_id = 'SYNCED_IN_TRASH'"
            ),
            1,
            "hard tombstone must stay while images/<id>.info exists in Eagle's trash"
        );
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM deleted_items WHERE eagle_id = 'SOFT_IN_TRASH'"
            ),
            1,
            "reimportable tombstone must stay while images/<id>.info exists in Eagle's trash"
        );
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM deleted_items WHERE eagle_id = 'UNSYNCED_OLD'"
            ),
            1,
            "tombstone newer than eagle sync-back watermark must stay"
        );
        assert_eq!(
            count(
                &state,
                "SELECT COUNT(*) FROM deleted_items WHERE eagle_id = 'RECENT'"
            ),
            1
        );
    }

    #[test]
    fn scheduled_backup_respects_policy_cadence_and_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let dest = dir.path().join("backups");
        let settings = dir.path().join("desktop_settings.json");

        let state = DaemonState::open(&db_path)
            .unwrap()
            .with_data_dir(dir.path())
            .with_mcp_settings(&settings);
        {
            let mut db = state.db.lock().unwrap();
            db.upsert_items_batch(&[item(1, None)]).unwrap();
        }

        // Disabled by default -> no backup.
        std::fs::write(
            &settings,
            serde_json::json!({
                "backup": {
                    "destination": dest,
                    "backup_enabled": false,
                    "cadence": "Daily",
                    "retention_count": 2,
                    "pre_ai_backup_enabled": true
                }
            })
            .to_string(),
        )
        .unwrap();
        let t0 = 1_767_052_800_000i64;
        assert!(run_scheduled_backup_pass(&state, t0).unwrap().is_none());

        // Enable Weekly cadence -> first run writes, 3 days later skips, 7 days later writes.
        std::fs::write(
            &settings,
            serde_json::json!({
                "backup": {
                    "destination": dest,
                    "backup_enabled": true,
                    "cadence": "Weekly",
                    "retention_count": 2,
                    "pre_ai_backup_enabled": true
                }
            })
            .to_string(),
        )
        .unwrap();
        let first = run_scheduled_backup_pass(&state, t0).unwrap().unwrap();
        assert_eq!(
            first.entry.metadata.reason,
            phoenix_db::layout::BackupReason::Scheduled
        );
        assert!(
            run_scheduled_backup_pass(&state, t0 + 3 * DAY_MS)
                .unwrap()
                .is_none()
        );
        let second = run_scheduled_backup_pass(&state, t0 + 7 * DAY_MS)
            .unwrap()
            .unwrap();
        assert_eq!(second.entry.metadata.item_count, 1);
        let third = run_scheduled_backup_pass(&state, t0 + 14 * DAY_MS)
            .unwrap()
            .unwrap();
        assert_eq!(third.pruned.len(), 1);
        assert_eq!(
            phoenix_db::layout::list_backups(&dest, None).unwrap().len(),
            2
        );
    }

    #[test]
    fn daily_pre_ai_backup_triggers_only_on_mutating_mcp_calls_and_dedupes_across_restarts() {
        use phoenix_protocol::McpToolCall;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let dest = dir.path().join("backups");
        let settings = dir.path().join("desktop_settings.json");
        std::fs::write(
            &settings,
            json!({
                "mcp_enabled": true,
                "mcp_write_mode": "DirectControl",
                "read_only_mode": false,
                "backup": {
                    "destination": dest,
                    "backup_enabled": false,
                    "cadence": "Daily",
                    "retention_count": 14,
                    "pre_ai_backup_enabled": true
                }
            })
            .to_string(),
        )
        .unwrap();

        let state = DaemonState::open(&db_path)
            .unwrap()
            .with_data_dir(dir.path())
            .with_mcp_settings(&settings);
        {
            let mut db = state.db.lock().unwrap();
            db.upsert_items_batch(&[item(1, None)]).unwrap();
        }

        // Read-only MCP tools must NOT trigger a pre-AI backup.
        let stats = crate::mcp::dispatch_mcp_tool_with_state(
            &state,
            &McpToolCall {
                name: "suzaku_stats".into(),
                arguments: json!({}),
            },
        );
        assert!(stats.ok);
        let propose = crate::mcp::dispatch_mcp_tool_with_state(
            &state,
            &McpToolCall {
                name: "suzaku_propose_change_set".into(),
                arguments: json!({
                    "summary": "rate item 1",
                    "actor": "mcp",
                    "ops": [{ "SetRating": { "item_id": 1, "rating": 5 } }]
                }),
            },
        );
        assert!(propose.ok, "propose failed: {:?}", propose.payload);
        assert!(
            phoenix_db::layout::list_backups(&dest, None)
                .unwrap()
                .is_empty()
        );

        // First mutating MCP tool triggers a PreAi backup capturing the PRE-mutation rating (0).
        let apply1 = crate::mcp::dispatch_mcp_tool_with_state(
            &state,
            &McpToolCall {
                name: "suzaku_apply_change_set".into(),
                arguments: json!({
                    "summary": "rate item 1",
                    "actor": "mcp",
                    "ops": [{ "SetRating": { "item_id": 1, "rating": 5 } }]
                }),
            },
        );
        assert!(apply1.ok, "apply1 failed: {:?}", apply1.payload);
        let backups = phoenix_db::layout::list_backups(&dest, None).unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            backups[0].metadata.reason,
            phoenix_db::layout::BackupReason::PreAi
        );
        // Verify the PreAi snapshot captured the pre-mutation rating (0), not 5!
        let snap_conn = rusqlite::Connection::open(&backups[0].path).unwrap();
        let snap_rating: i64 = snap_conn
            .query_row("SELECT rating FROM items WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(snap_rating, 0);

        // Second mutating MCP call on the same day must NOT create a duplicate PreAi backup.
        let apply2 = crate::mcp::dispatch_mcp_tool_with_state(
            &state,
            &McpToolCall {
                name: "suzaku_apply_change_set".into(),
                arguments: json!({
                    "summary": "rate item 1 again",
                    "actor": "mcp",
                    "ops": [{ "SetRating": { "item_id": 1, "rating": 4 } }]
                }),
            },
        );
        assert!(apply2.ok);
        assert_eq!(
            phoenix_db::layout::list_backups(&dest, None).unwrap().len(),
            1
        );

        // Simulated daemon restart (fresh DaemonState with empty in-memory day cache) must still
        // see today's existing PreAi snapshot on disk and not duplicate it.
        drop(state);
        let restarted = DaemonState::open(&db_path)
            .unwrap()
            .with_data_dir(dir.path())
            .with_mcp_settings(&settings);
        let apply3 = crate::mcp::dispatch_mcp_tool_with_state(
            &restarted,
            &McpToolCall {
                name: "suzaku_apply_change_set".into(),
                arguments: json!({
                    "summary": "rate item 1 after restart",
                    "actor": "mcp",
                    "ops": [{ "SetRating": { "item_id": 1, "rating": 3 } }]
                }),
            },
        );
        assert!(apply3.ok);
        assert_eq!(
            phoenix_db::layout::list_backups(&dest, None).unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn assistant_batch_apply_triggers_daily_pre_ai_backup_before_mutating() {
        use axum::body::to_bytes;
        use axum::extract::State;
        use axum::{Extension, Json};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("suzaku.db");
        let dest = dir.path().join("backups");
        let settings = dir.path().join("desktop_settings.json");
        std::fs::write(
            &settings,
            json!({
                "read_only_mode": false,
                "backup": {
                    "destination": dest,
                    "backup_enabled": false,
                    "cadence": "Daily",
                    "retention_count": 14,
                    "pre_ai_backup_enabled": true
                }
            })
            .to_string(),
        )
        .unwrap();

        let state = DaemonState::open(&db_path)
            .unwrap()
            .with_data_dir(dir.path())
            .with_mcp_settings(&settings);
        {
            let mut db = state.db.lock().unwrap();
            db.upsert_items_batch(&[item(1, None)]).unwrap();
        }
        let mut proposal = crate::assistant::Proposal::for_test(
            "prop-backup-1".into(),
            crate::assistant::ProposalAction::Rate { stars: 5 },
        );
        proposal.summary = "Rate item 1".into();
        proposal.item_ids = vec![1];
        state.proposals.lock().unwrap().insert(proposal);

        let resp = crate::assistant::apply(
            State(state.clone()),
            Extension(crate::api::Caller {
                trusted: true,
                session_id: 1,
                is_browser_extension: false,
            }),
            Json(json!({ "proposalId": "prop-backup-1" })),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let _ = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();

        let backups = phoenix_db::layout::list_backups(&dest, None).unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            backups[0].metadata.reason,
            phoenix_db::layout::BackupReason::PreAi
        );
        // Live DB has rating 5, while PreAi snapshot still has rating 0.
        assert_eq!(count(&state, "SELECT rating FROM items WHERE id = 1"), 5);
        let snap_conn = rusqlite::Connection::open(&backups[0].path).unwrap();
        let snap_rating: i64 = snap_conn
            .query_row("SELECT rating FROM items WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(snap_rating, 0);
    }

    #[test]
    fn desktop_mcp_mutating_actions_trigger_pre_ai_backup_and_read_only_actions_do_not() {
        use phoenix_protocol::McpToolCall;
        use serde_json::json;

        let make_state = |dir: &Path, dest: &Path, read_only: bool, full_control: bool| {
            let db_path = dir.join("suzaku.db");
            let settings = dir.join("desktop_settings.json");
            std::fs::write(
                &settings,
                json!({
                    "mcp_enabled": true,
                    "mcp_write_mode": if full_control { "DirectControl" } else { "ReadOnly" },
                    "read_only_mode": read_only,
                    "backup": {
                        "destination": dest,
                        "backup_enabled": false,
                        "cadence": "Daily",
                        "retention_count": 14,
                        "pre_ai_backup_enabled": true
                    }
                })
                .to_string(),
            )
            .unwrap();
            let state = DaemonState::open(&db_path)
                .unwrap()
                .with_data_dir(dir)
                .with_mcp_settings(&settings);
            {
                let mut db = state.db.lock().unwrap();
                db.upsert_items_batch(&[item(1, None)]).unwrap();
            }
            state
        };

        // Read-only desktop actions must NOT create a pre-AI backup.
        let d_ro = tempfile::tempdir().unwrap();
        let dest_ro = d_ro.path().join("backups");
        let state_ro = make_state(d_ro.path(), &dest_ro, false, true);
        for call in [
            McpToolCall {
                name: "suzaku_viewer_control".into(),
                arguments: json!({ "action": "zoom", "level": 2.0 }),
            },
            McpToolCall {
                name: "suzaku_plugins".into(),
                arguments: json!({ "op": "list" }),
            },
            McpToolCall {
                name: "suzaku_run_action".into(),
                arguments: json!({ "action": { "type": "navigate", "target": "all" } }),
            },
        ] {
            let _ = crate::mcp::dispatch_mcp_tool_with_state(&state_ro, &call);
        }
        assert!(
            phoenix_db::layout::list_backups(&dest_ro, None)
                .unwrap()
                .is_empty(),
            "read-only desktop MCP actions must not trigger a pre-AI backup"
        );

        // Mutating actions under Read-Only Mode or without DirectControl must NOT trigger backup.
        let d_guard = tempfile::tempdir().unwrap();
        let dest_guard = d_guard.path().join("backups");
        let state_locked = make_state(d_guard.path(), &dest_guard, true, true);
        let _ = crate::mcp::dispatch_mcp_tool_with_state(
            &state_locked,
            &McpToolCall {
                name: "suzaku_viewer_control".into(),
                arguments: json!({ "action": "rotate" }),
            },
        );
        let _ = crate::mcp::dispatch_mcp_tool_with_state(
            &state_locked,
            &McpToolCall {
                name: "suzaku_run_action".into(),
                arguments: json!({ "action": { "type": "mutate_items", "item_ids": [1], "rating": 5 } }),
            },
        );
        assert!(
            phoenix_db::layout::list_backups(&dest_guard, None)
                .unwrap()
                .is_empty(),
            "read_only_mode must prevent pre-AI backups on blocked desktop writes"
        );

        // Mutating desktop actions (`suzaku_viewer_control` rotate/flip, `suzaku_plugins` run,
        // `suzaku_run_action` mutate_items/auto_tag/extract_prompt_tags) DO trigger a PreAi backup.
        for (label, call) in [
            (
                "viewer rotate",
                McpToolCall {
                    name: "suzaku_viewer_control".into(),
                    arguments: json!({ "action": "rotate" }),
                },
            ),
            (
                "viewer flip",
                McpToolCall {
                    name: "suzaku_viewer_control".into(),
                    arguments: json!({ "action": "flip" }),
                },
            ),
            (
                "plugins run",
                McpToolCall {
                    name: "suzaku_plugins".into(),
                    arguments: json!({ "op": "run", "plugin_id": "demo", "action_id": "go" }),
                },
            ),
            (
                "raw mutate_items",
                McpToolCall {
                    name: "suzaku_run_action".into(),
                    arguments: json!({ "action": { "type": "mutate_items", "item_ids": [1], "rating": 5 } }),
                },
            ),
            (
                "raw extract_prompt_tags",
                McpToolCall {
                    name: "suzaku_run_action".into(),
                    arguments: json!({ "action": { "type": "extract_prompt_tags", "item_ids": [1] } }),
                },
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("backups");
            let state = make_state(dir.path(), &dest, false, true);
            let _ = crate::mcp::dispatch_mcp_tool_with_state(&state, &call);
            let backups = phoenix_db::layout::list_backups(&dest, None).unwrap();
            assert_eq!(
                backups.len(),
                1,
                "{label} should create a daily PreAi backup before forwarding"
            );
            assert_eq!(
                backups[0].metadata.reason,
                phoenix_db::layout::BackupReason::PreAi
            );
        }
    }
}
