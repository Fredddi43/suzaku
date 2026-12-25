//! SQLite space reclamation, planner maintenance, and watermark-safe tombstone pruning.
//!
//! Fresh databases enable `auto_vacuum = INCREMENTAL` before page 1 is written (see
//! [`crate::schema::configure_connection`]). Existing databases transition through a guarded
//! one-time [`ensure_incremental_auto_vacuum`] pass that checks transaction state, database size,
//! free disk space, and lock contention before running `VACUUM`. Ongoing reclamation uses
//! bounded [`incremental_vacuum`] passes paired with [`optimize_connection`].

use std::path::{Path, PathBuf};

use phoenix_core::{PhoenixError, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

/// Default page budget per bounded `PRAGMA incremental_vacuum(N)` step (4,096 × 4 KiB = 16 MiB).
pub const DEFAULT_INCREMENTAL_VACUUM_PAGES: u32 = 4_096;

/// Upper bound on rows inspected per index during `PRAGMA optimize` (SQLite recommended default).
pub const DEFAULT_ANALYSIS_LIMIT: u32 = 400;

/// `schema_meta` key storing the newest Suzaku -> Eagle sync-back completion timestamp (ms).
pub const EAGLE_SYNC_BACK_WATERMARK_KEY: &str = "eagle_sync_back_watermark_ms";

/// `schema_meta` key recording the lower bound (ms) of retained rows in `deleted_items`.
pub const TOMBSTONES_SINCE_KEY: &str = "tombstones_since_ms";

/// Maximum database size eligible for automatic one-time `VACUUM` directly after a schema upgrade.
/// Larger databases defer the transition to background daemon maintenance so opening never stalls.
pub const MIGRATION_VACUUM_MAX_DB_BYTES: u64 = 32 * 1024 * 1024;

const MIGRATION_VACUUM_BUSY_TIMEOUT_MS: u32 = 250;
const MAINTENANCE_VACUUM_BUSY_TIMEOUT_MS: u32 = 1_000;
const VACUUM_EXTRA_SPACE_MARGIN_BYTES: u64 = 64 * 1024 * 1024;

fn storage(context: &str) -> impl FnOnce(rusqlite::Error) -> PhoenixError + '_ {
    move |e| PhoenixError::Storage(format!("{context}: {e}"))
}

/// SQLite `PRAGMA auto_vacuum` mode stored in the database header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoVacuumMode {
    None,
    Full,
    Incremental,
}

impl AutoVacuumMode {
    fn from_pragma(raw: i64) -> Self {
        match raw {
            1 => Self::Full,
            2 => Self::Incremental,
            _ => Self::None,
        }
    }

    const fn as_pragma(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::Full => "FULL",
            Self::Incremental => "INCREMENTAL",
        }
    }
}

/// Reads the active `PRAGMA auto_vacuum` mode.
pub fn auto_vacuum_mode(conn: &Connection) -> Result<AutoVacuumMode> {
    let raw: i64 = conn
        .query_row("PRAGMA auto_vacuum;", [], |r| r.get(0))
        .map_err(storage("read PRAGMA auto_vacuum"))?;
    Ok(AutoVacuumMode::from_pragma(raw))
}

/// Returns the number of unused pages currently on SQLite's freelist.
pub fn freelist_count(conn: &Connection) -> Result<u64> {
    let raw: i64 = conn
        .query_row("PRAGMA freelist_count;", [], |r| r.get(0))
        .map_err(storage("read PRAGMA freelist_count"))?;
    Ok(u64::try_from(raw).unwrap_or(0))
}

/// Returns the total number of pages in the main database file.
pub fn page_count(conn: &Connection) -> Result<u64> {
    let raw: i64 = conn
        .query_row("PRAGMA page_count;", [], |r| r.get(0))
        .map_err(storage("read PRAGMA page_count"))?;
    Ok(u64::try_from(raw).unwrap_or(0))
}

/// Returns the database page size in bytes.
pub fn page_size(conn: &Connection) -> Result<u64> {
    let raw: i64 = conn
        .query_row("PRAGMA page_size;", [], |r| r.get(0))
        .map_err(storage("read PRAGMA page_size"))?;
    Ok(u64::try_from(raw).unwrap_or(4096))
}

/// Returns the filesystem path of the `main` database, or `None` for in-memory/temp databases.
pub fn database_file_path(conn: &Connection) -> Option<PathBuf> {
    let path: String = conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main'",
            [],
            |r| r.get(0),
        )
        .ok()?;
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// Guardrails for the one-time `auto_vacuum = INCREMENTAL` + `VACUUM` transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacuumTransitionOptions {
    /// Defer if `page_count * page_size` exceeds this byte limit (`None` = no size cap).
    pub max_db_bytes: Option<u64>,
    /// Bounded busy timeout (ms) used while attempting `VACUUM`, restored afterwards.
    pub busy_timeout_ms: u32,
    /// Extra free disk space headroom required on top of `2 * db_bytes`.
    pub min_free_space_margin_bytes: u64,
    /// Run a best-effort `PRAGMA wal_checkpoint(PASSIVE)` after `VACUUM` completes.
    pub checkpoint_wal: bool,
}

impl VacuumTransitionOptions {
    /// Conservative guardrails for running right after a schema upgrade on open.
    pub const fn for_migration() -> Self {
        Self {
            max_db_bytes: Some(MIGRATION_VACUUM_MAX_DB_BYTES),
            busy_timeout_ms: MIGRATION_VACUUM_BUSY_TIMEOUT_MS,
            min_free_space_margin_bytes: VACUUM_EXTRA_SPACE_MARGIN_BYTES,
            checkpoint_wal: true,
        }
    }

    /// Background daemon maintenance guardrails (allows larger libraries when disk space permits).
    pub const fn for_maintenance() -> Self {
        Self {
            max_db_bytes: None,
            busy_timeout_ms: MAINTENANCE_VACUUM_BUSY_TIMEOUT_MS,
            min_free_space_margin_bytes: VACUUM_EXTRA_SPACE_MARGIN_BYTES,
            checkpoint_wal: true,
        }
    }
}

/// Outcome of [`ensure_incremental_auto_vacuum`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VacuumTransition {
    /// Database header already had `auto_vacuum = INCREMENTAL`.
    AlreadyIncremental,
    /// Database had zero pages, so `auto_vacuum = INCREMENTAL` was enabled without `VACUUM`.
    EnabledOnEmpty,
    /// One-time `VACUUM` rebuilt the database into `auto_vacuum = INCREMENTAL`.
    Vacuumed {
        pages_before: u64,
        pages_after: u64,
        page_size: u64,
    },
    /// Deferred because the connection is inside an open transaction.
    DeferredInTransaction,
    /// Deferred because the database exceeds `max_db_bytes`.
    DeferredTooLarge { db_bytes: u64, limit_bytes: u64 },
    /// Deferred because the volume lacks enough free space for a safe `VACUUM`.
    DeferredInsufficientSpace {
        needed_bytes: u64,
        available_bytes: u64,
    },
    /// Deferred because another connection held a conflicting lock during `VACUUM`.
    DeferredBusy,
}

/// Transitions an existing database to `auto_vacuum = INCREMENTAL` with safety guards.
///
/// Never runs `VACUUM` inside an active transaction, defers cleanly on lock contention, size
/// limits, or low disk space, and restores the connection's original `busy_timeout` and
/// `auto_vacuum` mode if `VACUUM` fails.
pub fn ensure_incremental_auto_vacuum(
    conn: &Connection,
    opts: VacuumTransitionOptions,
) -> Result<VacuumTransition> {
    let prior_mode = auto_vacuum_mode(conn)?;
    if prior_mode == AutoVacuumMode::Incremental {
        return Ok(VacuumTransition::AlreadyIncremental);
    }
    if !conn.is_autocommit() {
        return Ok(VacuumTransition::DeferredInTransaction);
    }
    let pages_before = page_count(conn)?;
    let ps = page_size(conn)?;
    if pages_before == 0 {
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
            .map_err(storage("enable incremental auto_vacuum on empty db"))?;
        return Ok(VacuumTransition::EnabledOnEmpty);
    }
    let db_bytes = pages_before.saturating_mul(ps);
    if let Some(limit_bytes) = opts.max_db_bytes
        && db_bytes > limit_bytes
    {
        return Ok(VacuumTransition::DeferredTooLarge {
            db_bytes,
            limit_bytes,
        });
    }
    if let Some(db_path) = database_file_path(conn)
        && let Some(dir) = db_path.parent().filter(|p| !p.as_os_str().is_empty())
    {
        let needed_bytes = db_bytes
            .saturating_mul(2)
            .saturating_add(opts.min_free_space_margin_bytes);
        if let Ok(available_bytes) = fs2::available_space(dir)
            && available_bytes < needed_bytes
        {
            return Ok(VacuumTransition::DeferredInsufficientSpace {
                needed_bytes,
                available_bytes,
            });
        }
    }

    let prior_timeout: i64 = conn
        .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
        .unwrap_or(5_000);
    conn.execute_batch(&format!("PRAGMA busy_timeout = {};", opts.busy_timeout_ms))
        .map_err(storage("set vacuum busy_timeout"))?;

    let vacuum_result = conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;");
    let _ = conn.execute_batch(&format!("PRAGMA busy_timeout = {prior_timeout};"));

    let restore_mode = format!("PRAGMA auto_vacuum = {};", prior_mode.as_pragma());
    match vacuum_result {
        Ok(()) => {
            if opts.checkpoint_wal {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
            }
            let pages_after = page_count(conn)?;
            Ok(VacuumTransition::Vacuumed {
                pages_before,
                pages_after,
                page_size: ps,
            })
        }
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            let _ = conn.execute_batch(&restore_mode);
            Ok(VacuumTransition::DeferredBusy)
        }
        Err(err) => {
            let _ = conn.execute_batch(&restore_mode);
            Err(storage("vacuum for incremental auto_vacuum")(err))
        }
    }
}

/// Result of a bounded [`incremental_vacuum`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactionReport {
    /// Net pages returned to the OS (`pages_before - pages_after`).
    pub pages_reclaimed: u64,
    /// Freelist pages before reclamation.
    pub freelist_before: u64,
    /// Freelist pages remaining after reclamation.
    pub freelist_after: u64,
    /// Database page size in bytes.
    pub page_size: u64,
}

impl CompactionReport {
    /// Approximate bytes reclaimed from the main database file.
    pub const fn bytes_reclaimed(&self) -> u64 {
        self.pages_reclaimed.saturating_mul(self.page_size)
    }
}

/// Reclaims up to `max_pages` freelist pages via `PRAGMA incremental_vacuum(N)`.
///
/// Returns a zero report if `auto_vacuum` is not `INCREMENTAL` or there are no freelist pages.
/// When pages are reclaimed outside an active transaction, runs a best-effort passive WAL
/// checkpoint so the shortened file size is reflected on disk without blocking readers.
pub fn incremental_vacuum(conn: &Connection, max_pages: u32) -> Result<CompactionReport> {
    let ps = page_size(conn)?;
    let freelist_before = freelist_count(conn)?;
    if max_pages == 0
        || freelist_before == 0
        || auto_vacuum_mode(conn)? != AutoVacuumMode::Incremental
    {
        return Ok(CompactionReport {
            pages_reclaimed: 0,
            freelist_before,
            freelist_after: freelist_before,
            page_size: ps,
        });
    }
    let pages_before = page_count(conn)?;
    // SQLite's `PRAGMA incremental_vacuum(N)` yields one result row per page reclaimed;
    // stepping all rows is required (`execute_batch` only steps once).
    {
        let mut stmt = conn
            .prepare(&format!("PRAGMA incremental_vacuum({max_pages});"))
            .map_err(storage("prepare PRAGMA incremental_vacuum"))?;
        let mut rows = stmt
            .query([])
            .map_err(storage("query PRAGMA incremental_vacuum"))?;
        while rows
            .next()
            .map_err(storage("step PRAGMA incremental_vacuum"))?
            .is_some()
        {}
    }
    let pages_after = page_count(conn)?;
    let freelist_after = freelist_count(conn)?;
    let pages_reclaimed = pages_before.saturating_sub(pages_after);
    if (pages_reclaimed > 0 || freelist_after < freelist_before) && conn.is_autocommit() {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    }
    Ok(CompactionReport {
        pages_reclaimed,
        freelist_before,
        freelist_after,
        page_size: ps,
    })
}

/// Runs bounded SQLite query-planner maintenance (`PRAGMA analysis_limit` + `PRAGMA optimize`).
pub fn optimize_connection(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "PRAGMA analysis_limit = {DEFAULT_ANALYSIS_LIMIT};
         PRAGMA optimize;"
    ))
    .map_err(storage("run PRAGMA optimize"))
}

/// Parameters controlling watermark-safe tombstone retention pruning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TombstonePruneOptions {
    /// Prune eligible tombstones strictly older than this timestamp (ms since Unix epoch).
    pub cutoff_ms: i64,
    /// Optional Suzaku -> Eagle sync-back completion timestamp (ms), e.g. from
    /// `<data_dir>/eagle-sync/state.json`. Combined with `schema_meta['eagle_sync_back_watermark_ms']`.
    pub eagle_sync_back_ms: Option<i64>,
    /// Optional minimum cursor (ms) across known sync clients; tombstones at or after this
    /// timestamp are retained even when older than `cutoff_ms`.
    pub client_sync_watermark_ms: Option<i64>,
}

/// Counts of rows removed during [`prune_tombstones`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TombstonePruneReport {
    /// Rows removed from `deleted_items`.
    pub deleted_items_pruned: u64,
    /// Rows removed from `eagle_deleted_versions`.
    pub eagle_deleted_versions_pruned: u64,
    /// Updated `schema_meta['tombstones_since_ms']` floor if rows were pruned from `deleted_items`.
    pub tombstones_since_ms: Option<i64>,
}

fn read_meta_string(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row("SELECT value FROM schema_meta WHERE key = ?1", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .map_err(storage("read schema_meta"))
}

fn read_meta_i64(conn: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(read_meta_string(conn, key)?.and_then(|v| v.trim().parse::<i64>().ok()))
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |r| r.get(0),
    )
    .map_err(storage("check sqlite_master table"))
}

fn is_plain_eagle_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_eagle_library(root: &Path) -> bool {
    root.join("metadata.json").is_file() && root.join("images").is_dir()
}

/// Returns `true` only when `images/<eagle_id>.info` is positively confirmed absent (`NotFound`)
/// inside a mounted, valid Eagle library. Any other I/O error or non-plain ID returns `false`
/// so tombstones are safely retained.
fn eagle_item_absent_on_disk(images_dir: &Path, eagle_id: &str) -> bool {
    if !is_plain_eagle_id(eagle_id) {
        return false;
    }
    match std::fs::symlink_metadata(images_dir.join(format!("{eagle_id}.info"))) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Ok(_) | Err(_) => false,
    }
}

/// Prunes expired rows from `deleted_items` and `eagle_deleted_versions` without breaking sync
/// watermarks, deferred Eagle deletions, or monotonic item ID allocation.
///
/// Safety guarantees:
/// 1. Never prunes tombstones at or after `client_sync_watermark_ms` (when supplied).
/// 2. Preserves the single highest `item_id` tombstone whenever `MAX(deleted_items.item_id) >
///    MAX(items.id)` so `next_free_item_id_in_tx` never reuses a previously deleted ID.
/// 3. Never prunes any deletion listed in `eagle_sync_deferred_deletions`.
/// 4. On adopted Eagle libraries (`library_root` or `eagle_sync_watermark` present), Eagle keeps
///    trashed `images/<eagle_id>.info` folders on disk until Eagle's trash is emptied, and Eagle ->
///    Suzaku sync treats any ID absent from both `items` and `deleted_items` as a brand-new item.
///    Therefore, `deleted_items` rows (both `reimportable = 0` and `reimportable = 1`) are NEVER
///    blind-pruned solely by timestamp or sync watermark: they are pruned only when the item is
///    already present in `items` OR `images/<eagle_id>.info` is positively confirmed absent from
///    the mounted, valid Eagle library on disk.
/// 5. Advances `schema_meta['tombstones_since_ms']` whenever `deleted_items` rows are pruned.
/// 6. Prunes orphaned, re-imported, `reimportable = 1`, or post-sync-back rows from
///    `eagle_deleted_versions` (clamping Eagle libraries by both `effective_cutoff` and the
///    Suzaku -> Eagle sync-back watermark).
pub fn prune_tombstones(
    conn: &mut Connection,
    opts: TombstonePruneOptions,
) -> Result<TombstonePruneReport> {
    let effective_cutoff = match opts.client_sync_watermark_ms {
        Some(wm) => opts.cutoff_ms.min(wm),
        None => opts.cutoff_ms,
    };

    // On an adopted Eagle library, check disk absence outside the SQLite write lock so slow
    // volumes (NAS/external drives) never stall concurrent writers.
    let precheck_library_root = read_meta_string(conn, "library_root")?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let precheck_absent_ids: Vec<String> = if let Some(ref root_str) = precheck_library_root {
        let root = Path::new(root_str);
        if is_valid_eagle_library(root) {
            let images_dir = root.join("images");
            let mut stmt = conn
                .prepare(
                    "SELECT d.eagle_id
                     FROM deleted_items d
                     WHERE d.deleted_at_ms < ?1
                       AND NOT EXISTS (SELECT 1 FROM items i WHERE i.eagle_id = d.eagle_id)",
                )
                .map_err(storage("prepare candidate eagle tombstone lookup"))?;
            let candidates: Vec<String> = stmt
                .query_map([effective_cutoff], |r| r.get(0))
                .map_err(storage("query candidate eagle tombstones"))?
                .collect::<rusqlite::Result<_>>()
                .map_err(storage("read candidate eagle tombstone"))?;
            let mut absent = Vec::new();
            for eagle_id in candidates {
                if eagle_item_absent_on_disk(&images_dir, &eagle_id) {
                    absent.push(eagle_id);
                }
            }
            // Re-verify that the library is still mounted/valid after scanning so a drive
            // disconnect mid-scan cannot make remaining items appear absent.
            if is_valid_eagle_library(root) {
                absent
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage("begin tombstone prune tx"))?;

    let library_root = read_meta_string(&tx, "library_root")?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let eagle_import_wm = read_meta_i64(&tx, "eagle_sync_watermark")?;
    let db_sync_back_wm = read_meta_i64(&tx, EAGLE_SYNC_BACK_WATERMARK_KEY)?;
    let eagle_sync_back_wm = match (db_sync_back_wm, opts.eagle_sync_back_ms) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let has_eagle_library = library_root.is_some() || eagle_import_wm.is_some();

    let has_deferred = table_exists(&tx, "eagle_sync_deferred_deletions")?;
    let has_versions = table_exists(&tx, "eagle_deleted_versions")?;

    // Preserve the single high-water-mark item_id tombstone if it exceeds MAX(items.id) so
    // `next_free_item_id_in_tx` remains strictly monotonic without needing extra state.
    let max_live_id: i64 = tx
        .query_row("SELECT COALESCE(MAX(id), 0) FROM items", [], |r| r.get(0))
        .map_err(storage("read max live item id"))?;
    let max_deleted_id: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(item_id), 0) FROM deleted_items",
            [],
            |r| r.get(0),
        )
        .map_err(storage("read max tombstone item id"))?;
    let protected_item_id: i64 = if max_deleted_id > max_live_id {
        max_deleted_id
    } else {
        -1
    };

    let deferred_guard_deleted = if has_deferred {
        "AND NOT EXISTS (
             SELECT 1 FROM eagle_sync_deferred_deletions p
             WHERE p.eagle_id = deleted_items.eagle_id
               AND p.item_id = deleted_items.item_id
               AND p.deleted_at_ms = deleted_items.deleted_at_ms
         )"
    } else {
        ""
    };

    let (deleted_items_pruned, max_pruned_at) = {
        let mut pruned: u64 = 0;
        let mut newest: Option<i64> = None;
        let mut collect = |rows: rusqlite::Rows<'_>| -> Result<()> {
            let mut rows = rows;
            while let Some(row) = rows.next().map_err(storage("step tombstone prune"))? {
                let at: i64 = row.get(0).map_err(storage("read pruned deleted_at_ms"))?;
                pruned += 1;
                newest = Some(newest.map_or(at, |prev| prev.max(at)));
            }
            Ok(())
        };

        if !has_eagle_library {
            let sql = format!(
                "DELETE FROM deleted_items
                 WHERE deleted_at_ms < ?1
                   AND item_id != ?2
                   {deferred_guard_deleted}
                 RETURNING deleted_at_ms"
            );
            let mut stmt = tx
                .prepare(&sql)
                .map_err(storage("prepare native tombstone prune"))?;
            let rows = stmt
                .query(rusqlite::params![effective_cutoff, protected_item_id])
                .map_err(storage("execute native tombstone prune"))?;
            collect(rows)?;
        } else {
            // 1. Always safe to prune tombstones for items already re-imported into `items`.
            let reimported_sql = format!(
                "DELETE FROM deleted_items
                 WHERE deleted_at_ms < ?1
                   AND item_id != ?2
                   {deferred_guard_deleted}
                   AND EXISTS (SELECT 1 FROM items i WHERE i.eagle_id = deleted_items.eagle_id)
                 RETURNING deleted_at_ms"
            );
            let mut reimported_stmt = tx
                .prepare(&reimported_sql)
                .map_err(storage("prepare reimported tombstone prune"))?;
            let rows = reimported_stmt
                .query(rusqlite::params![effective_cutoff, protected_item_id])
                .map_err(storage("execute reimported tombstone prune"))?;
            collect(rows)?;

            // 2. Prune tombstones (both `reimportable = 0` and `reimportable = 1`) whose
            //    `images/<eagle_id>.info` directory was positively confirmed absent from the
            //    mounted Eagle library on disk.
            if library_root == precheck_library_root && !precheck_absent_ids.is_empty() {
                let absent_sql = format!(
                    "DELETE FROM deleted_items
                     WHERE eagle_id = ?1
                       AND deleted_at_ms < ?2
                       AND item_id != ?3
                       {deferred_guard_deleted}
                     RETURNING deleted_at_ms"
                );
                let mut absent_stmt = tx
                    .prepare(&absent_sql)
                    .map_err(storage("prepare absent eagle tombstone prune"))?;
                for eagle_id in &precheck_absent_ids {
                    let rows = absent_stmt
                        .query(rusqlite::params![
                            eagle_id,
                            effective_cutoff,
                            protected_item_id
                        ])
                        .map_err(storage("execute absent eagle tombstone prune"))?;
                    collect(rows)?;
                }
            }
        }
        (pruned, newest)
    };

    let tombstones_since_ms = if let Some(max_pruned) = max_pruned_at {
        let prior = read_meta_i64(&tx, TOMBSTONES_SINCE_KEY)?;
        let floor = prior.map_or(max_pruned, |prev| prev.max(max_pruned));
        tx.execute(
            "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![TOMBSTONES_SINCE_KEY, floor.to_string()],
        )
        .map_err(storage("update tombstones_since_ms"))?;
        Some(floor)
    } else {
        None
    };

    let eagle_deleted_versions_pruned = if has_versions {
        let deferred_guard_versions = if has_deferred {
            "AND NOT EXISTS (
                 SELECT 1 FROM eagle_sync_deferred_deletions p
                 WHERE p.eagle_id = eagle_deleted_versions.eagle_id
                   AND p.item_id = eagle_deleted_versions.item_id
             )"
        } else {
            ""
        };
        let versions_cutoff: Option<i64> = if !has_eagle_library {
            Some(effective_cutoff)
        } else {
            eagle_sync_back_wm.map(|wm| effective_cutoff.min(wm))
        };
        let removed = match versions_cutoff {
            Some(cutoff) => tx
                .execute(
                    &format!(
                        "DELETE FROM eagle_deleted_versions
                         WHERE (
                             NOT EXISTS (
                                 SELECT 1 FROM deleted_items d
                                 WHERE d.eagle_id = eagle_deleted_versions.eagle_id
                                   AND d.item_id = eagle_deleted_versions.item_id
                             )
                             OR EXISTS (
                                 SELECT 1 FROM items i
                                 WHERE i.eagle_id = eagle_deleted_versions.eagle_id
                             )
                             OR EXISTS (
                                 SELECT 1 FROM deleted_items d
                                 WHERE d.eagle_id = eagle_deleted_versions.eagle_id
                                   AND d.item_id = eagle_deleted_versions.item_id
                                   AND (d.reimportable != 0 OR d.deleted_at_ms < ?1)
                             )
                         )
                         {deferred_guard_versions}"
                    ),
                    [cutoff],
                )
                .map_err(storage("prune eagle_deleted_versions"))?,
            None => tx
                .execute(
                    &format!(
                        "DELETE FROM eagle_deleted_versions
                         WHERE (
                             NOT EXISTS (
                                 SELECT 1 FROM deleted_items d
                                 WHERE d.eagle_id = eagle_deleted_versions.eagle_id
                                   AND d.item_id = eagle_deleted_versions.item_id
                             )
                             OR EXISTS (
                                 SELECT 1 FROM items i
                                 WHERE i.eagle_id = eagle_deleted_versions.eagle_id
                             )
                             OR EXISTS (
                                 SELECT 1 FROM deleted_items d
                                 WHERE d.eagle_id = eagle_deleted_versions.eagle_id
                                   AND d.item_id = eagle_deleted_versions.item_id
                                   AND d.reimportable != 0
                             )
                         )
                         {deferred_guard_versions}"
                    ),
                    [],
                )
                .map_err(storage("prune eagle_deleted_versions"))?,
        };
        u64::try_from(removed).unwrap_or(0)
    } else {
        0
    };

    tx.commit().map_err(storage("commit tombstone prune tx"))?;
    Ok(TombstonePruneReport {
        deleted_items_pruned,
        eagle_deleted_versions_pruned,
        tombstones_since_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;
    use crate::items::next_free_item_id_in_tx;

    fn seed_bulky_items(conn: &Connection, count: i64) {
        let tx = conn.unchecked_transaction().expect("seed tx");
        let filler = "x".repeat(400);
        for i in 1..=count {
            tx.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, annotation, tags_text)
                 VALUES (?1, ?2, ?3, 'jpg', 'image', ?4, ?4, ?5, 'tag1 tag2')",
                rusqlite::params![
                    i,
                    format!("BULK{i:06}"),
                    format!("sample_item_{i:06}_{filler}"),
                    1_000_000 + i,
                    format!("note_{i}_{filler}")
                ],
            )
            .expect("insert bulky item");
        }
        tx.commit().expect("commit seed");
    }

    #[test]
    fn incremental_vacuum_reclaims_freed_pages_bounded_and_shrinks_file_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("compact.db");
        let db = PhoenixDb::open(&path).expect("open");
        assert_eq!(
            auto_vacuum_mode(db.conn()).expect("mode"),
            AutoVacuumMode::Incremental
        );

        // The empty schema's own pages (they grow with every migration) are not the data's.
        db.conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint empty");
        let pages_schema = page_count(db.conn()).expect("pages of the empty schema");

        seed_bulky_items(db.conn(), 800);
        // Checkpoint so the main DB file reflects all allocated pages.
        db.conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint");
        let pages_peak = page_count(db.conn()).expect("pages peak");
        let file_bytes_peak = std::fs::metadata(&path).expect("meta").len();

        // Delete almost all items to populate the freelist (simulating trash/undo purges).
        db.conn()
            .execute("DELETE FROM items WHERE id <= 750", [])
            .expect("delete");
        let free_before = freelist_count(db.conn()).expect("freelist");
        assert!(
            free_before > 30,
            "expected substantial freelist after bulk delete, got {free_before}"
        );

        // Bounded step reclaims at most `max_pages` pages in one pass.
        let step = incremental_vacuum(db.conn(), 8).expect("bounded step");
        assert!(step.pages_reclaimed > 0 && step.pages_reclaimed <= 8);
        assert!(step.freelist_after < step.freelist_before);

        // Full bounded budget reclaims the rest and shrinks the on-disk file after checkpoint.
        let rest = incremental_vacuum(db.conn(), DEFAULT_INCREMENTAL_VACUUM_PAGES).expect("rest");
        assert!(rest.pages_reclaimed > 0);
        assert_eq!(rest.freelist_after, 0);
        assert!(rest.bytes_reclaimed() > 0);

        let pages_after = page_count(db.conn()).expect("pages after");
        assert!(
            pages_after - pages_schema < (pages_peak - pages_schema) / 2,
            "expected >50% reduction of the data's pages \
             ({pages_peak} -> {pages_after}, schema {pages_schema})"
        );

        db.conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint after");
        let file_bytes_after = std::fs::metadata(&path).expect("meta after").len();
        assert!(
            file_bytes_after < file_bytes_peak,
            "expected DB file on disk to shrink ({file_bytes_peak} -> {file_bytes_after})"
        );

        // Second pass with empty freelist is an instant no-op.
        let noop = incremental_vacuum(db.conn(), DEFAULT_INCREMENTAL_VACUUM_PAGES).expect("noop");
        assert_eq!(noop.pages_reclaimed, 0);
        assert_eq!(noop.freelist_after, 0);
    }

    #[test]
    fn guarded_vacuum_transition_respects_size_transaction_busy_and_concurrent_wal_readers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.db");
        {
            // Create a legacy auto_vacuum = NONE database in WAL mode.
            let conn = Connection::open(&path).expect("open");
            conn.execute_batch("PRAGMA auto_vacuum = NONE; PRAGMA journal_mode = WAL;")
                .expect("legacy pragmas");
            conn.execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT);
                 INSERT INTO t VALUES (1, zeroblob(4096)), (2, zeroblob(4096)), (3, zeroblob(4096));",
            )
            .expect("seed");
        }

        let conn = Connection::open(&path).expect("reopen");
        conn.execute_batch("PRAGMA busy_timeout = 4321;").unwrap();
        assert_eq!(auto_vacuum_mode(&conn).unwrap(), AutoVacuumMode::None);

        // 1. Defers when DB exceeds `max_db_bytes`.
        let too_large = ensure_incremental_auto_vacuum(
            &conn,
            VacuumTransitionOptions {
                max_db_bytes: Some(1024),
                ..VacuumTransitionOptions::for_migration()
            },
        )
        .expect("too large");
        assert!(matches!(
            too_large,
            VacuumTransition::DeferredTooLarge { .. }
        ));
        assert_eq!(auto_vacuum_mode(&conn).unwrap(), AutoVacuumMode::None);

        // 2. Defers inside an active transaction.
        conn.execute_batch("BEGIN;").unwrap();
        let in_tx = ensure_incremental_auto_vacuum(&conn, VacuumTransitionOptions::for_migration())
            .expect("in tx");
        assert_eq!(in_tx, VacuumTransition::DeferredInTransaction);
        conn.execute_batch("ROLLBACK;").unwrap();

        // 3. Defers when another writer holds a write lock, and restores `busy_timeout`.
        let other = Connection::open(&path).expect("other writer");
        other.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let busy = ensure_incremental_auto_vacuum(
            &conn,
            VacuumTransitionOptions {
                busy_timeout_ms: 50,
                ..VacuumTransitionOptions::for_migration()
            },
        )
        .expect("busy");
        assert_eq!(busy, VacuumTransition::DeferredBusy);
        let restored_timeout: i64 = conn
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(restored_timeout, 4321, "must restore prior busy_timeout");
        assert_eq!(auto_vacuum_mode(&conn).unwrap(), AutoVacuumMode::None);
        other.execute_batch("ROLLBACK;").unwrap();
        drop(other);

        // 4. Succeeds cleanly alongside an active concurrent WAL reader without corrupting WAL.
        let reader = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("reader");
        reader.execute_batch("BEGIN;").unwrap();
        let before_count: i64 = reader
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before_count, 3);

        let outcome =
            ensure_incremental_auto_vacuum(&conn, VacuumTransitionOptions::for_maintenance())
                .expect("vacuum with wal reader");
        assert!(matches!(outcome, VacuumTransition::Vacuumed { .. }));
        assert_eq!(
            auto_vacuum_mode(&conn).unwrap(),
            AutoVacuumMode::Incremental
        );

        // The pinned reader still reads its consistent snapshot cleanly, then releases it.
        let during_count: i64 = reader
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(during_count, 3);
        reader.execute_batch("COMMIT;").unwrap();

        // Post-VACUUM integrity check and second call is an instant no-op.
        let integrity: String = conn
            .query_row("PRAGMA quick_check(1);", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        assert_eq!(
            ensure_incremental_auto_vacuum(&conn, VacuumTransitionOptions::for_maintenance())
                .unwrap(),
            VacuumTransition::AlreadyIncremental
        );
    }

    #[test]
    fn optimize_connection_sets_bounded_analysis_limit_and_succeeds() {
        let db = PhoenixDb::open_in_memory().expect("open");
        optimize_connection(db.conn()).expect("optimize");
        let limit: u32 = db
            .conn()
            .query_row("PRAGMA analysis_limit;", [], |r| r.get(0))
            .expect("analysis_limit");
        assert_eq!(limit, DEFAULT_ANALYSIS_LIMIT);
    }

    #[test]
    fn tombstone_pruning_on_native_library_respects_watermarks_and_monotonic_item_ids() {
        let mut db = PhoenixDb::open_in_memory().expect("open");
        {
            let c = db.conn();
            // Insert items 1..=5, then delete 1, 2, 3, and 5 (leaving live item 4, so max deleted
            // item_id 5 > max live id 4).
            c.execute_batch(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, eagle_extra_json)
                 VALUES (1, 'E1', 'a', 'jpg', 'image', 1, 1, '{\"lastModified\":10}'),
                        (2, 'E2', 'b', 'jpg', 'image', 1, 1, '{\"lastModified\":20}'),
                        (3, 'E3', 'c', 'jpg', 'image', 1, 1, '{\"lastModified\":30}'),
                        (4, 'E4', 'd', 'jpg', 'image', 1, 1, '{\"lastModified\":40}'),
                        (5, 'E5', 'e', 'jpg', 'image', 1, 1, '{\"lastModified\":50}');
                 DELETE FROM items WHERE id IN (1, 2, 3, 5);
                 UPDATE deleted_items SET deleted_at_ms = 1_000 WHERE item_id = 1;
                 UPDATE deleted_items SET deleted_at_ms = 2_000 WHERE item_id = 2;
                 UPDATE deleted_items SET deleted_at_ms = 3_500 WHERE item_id = 3;
                 UPDATE deleted_items SET deleted_at_ms = 1_500 WHERE item_id = 5;
                 UPDATE schema_meta SET value = '0' WHERE key = 'tombstones_since_ms';",
            )
            .expect("seed");
        }

        // Cutoff is 5_000, but client sync watermark is 2_500:
        // - item 1 (1_000) and item 2 (2_000) are pruned
        // - item 3 (3_500) is >= client_sync_watermark_ms (2_500) -> retained
        // - item 5 (1_500) is the max_deleted_id (> max_live_id 4) -> retained in deleted_items,
        //   while its eagle_deleted_versions row IS pruned!
        let report = prune_tombstones(
            db.conn_mut(),
            TombstonePruneOptions {
                cutoff_ms: 5_000,
                eagle_sync_back_ms: None,
                client_sync_watermark_ms: Some(2_500),
            },
        )
        .expect("prune");
        assert_eq!(report.deleted_items_pruned, 2);
        assert_eq!(report.eagle_deleted_versions_pruned, 3);
        assert_eq!(report.tombstones_since_ms, Some(2_000));

        // Next allocated item ID must still be 6 (never reusing 5).
        let tx = db.conn_mut().transaction().expect("tx");
        assert_eq!(next_free_item_id_in_tx(&tx).expect("next id"), 6);
        tx.commit().unwrap();

        let remaining_deleted: Vec<i64> = db
            .conn()
            .prepare("SELECT item_id FROM deleted_items ORDER BY item_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(remaining_deleted, vec![3, 5]);

        let remaining_versions: Vec<i64> = db
            .conn()
            .prepare("SELECT item_id FROM eagle_deleted_versions ORDER BY item_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(remaining_versions, vec![3]);

        let floor: String = db
            .conn()
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'tombstones_since_ms'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(floor, "2000");
    }

    #[test]
    fn guarded_vacuum_transition_restores_full_auto_vacuum_mode_on_busy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("full_mode.db");
        {
            let conn = Connection::open(&path).expect("open");
            conn.execute_batch("PRAGMA auto_vacuum = FULL; PRAGMA journal_mode = WAL;")
                .expect("full pragmas");
            conn.execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT);
                 INSERT INTO t VALUES (1, zeroblob(4096));",
            )
            .expect("seed");
        }

        let conn = Connection::open(&path).expect("reopen");
        assert_eq!(auto_vacuum_mode(&conn).unwrap(), AutoVacuumMode::Full);

        let other = Connection::open(&path).expect("other writer");
        other.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let outcome = ensure_incremental_auto_vacuum(
            &conn,
            VacuumTransitionOptions {
                busy_timeout_ms: 50,
                ..VacuumTransitionOptions::for_migration()
            },
        )
        .expect("busy");
        assert_eq!(outcome, VacuumTransition::DeferredBusy);
        assert_eq!(
            auto_vacuum_mode(&conn).unwrap(),
            AutoVacuumMode::Full,
            "must restore prior FULL auto_vacuum mode on VACUUM failure"
        );
        other.execute_batch("ROLLBACK;").unwrap();
    }

    #[test]
    fn tombstone_pruning_on_unmounted_eagle_library_retains_unverified_tombstones_and_clamps_versions()
     {
        let mut db = PhoenixDb::open_in_memory().expect("open");
        {
            let c = db.conn();
            c.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES
                     ('library_root', '/nonexistent/unmounted/Photos.library'),
                     ('eagle_sync_watermark', '4000');
                 UPDATE schema_meta SET value = '0' WHERE key = 'tombstones_since_ms';
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, trashed_at_ms, suzaku_edited, eagle_extra_json)
                 VALUES
                     (1, 'HARD_OLD', 'a', 'jpg', 'image', 1, 1, 10, 16, '{\"lastModified\":10}'),
                     (2, 'HARD_DEFERRED', 'b', 'jpg', 'image', 1, 1, 10, 16, '{\"lastModified\":20}'),
                     (3, 'HARD_RECENT_SYNCED', 'c', 'jpg', 'image', 1, 1, 10, 16, '{\"lastModified\":30}'),
                     (4, 'REIMPORTABLE', 'd', 'jpg', 'image', 1, 1, 10, 0, '{\"lastModified\":40}'),
                     (5, 'REIMPORTED', 'e', 'jpg', 'image', 1, 1, 10, 16, '{\"lastModified\":50}'),
                     (99, 'LIVE_TOP', 'live', 'jpg', 'image', 1, 1, NULL, 0, '{}');
                 DELETE FROM items WHERE id IN (1, 2, 3, 4, 5);
                 -- Re-import REIMPORTED as live item 100.
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (100, 'REIMPORTED', 'e2', 'jpg', 'image', 1, 1);
                 UPDATE deleted_items SET deleted_at_ms = 1_000 WHERE eagle_id = 'HARD_OLD';
                 UPDATE deleted_items SET deleted_at_ms = 1_200 WHERE eagle_id = 'HARD_DEFERRED';
                 UPDATE deleted_items SET deleted_at_ms = 2_500 WHERE eagle_id = 'HARD_RECENT_SYNCED';
                 UPDATE deleted_items SET deleted_at_ms = 1_100 WHERE eagle_id = 'REIMPORTABLE';
                 UPDATE deleted_items SET deleted_at_ms = 1_300 WHERE eagle_id = 'REIMPORTED';
                 CREATE TABLE eagle_sync_deferred_deletions (
                     eagle_id TEXT PRIMARY KEY,
                     item_id INTEGER NOT NULL,
                     deleted_at_ms INTEGER NOT NULL
                 ) WITHOUT ROWID;
                 INSERT INTO eagle_sync_deferred_deletions VALUES ('HARD_DEFERRED', 2, 1200);
                 INSERT INTO eagle_deleted_versions VALUES ('ORPHAN', 88, 999);",
            )
            .expect("seed eagle library");
        }

        // Pass 1: library_root is unmounted and no sync-back watermark yet.
        // - Only REIMPORTED (live in `items`) prunes from `deleted_items`.
        // - Neither HARD_* (`reimportable = 0`) nor REIMPORTABLE (`reimportable = 1`) may be
        //   blind-pruned from `deleted_items` without confirming absence on disk.
        // - `eagle_deleted_versions` prunes REIMPORTABLE, REIMPORTED, and ORPHAN.
        let first = prune_tombstones(
            db.conn_mut(),
            TombstonePruneOptions {
                cutoff_ms: 2_000,
                eagle_sync_back_ms: None,
                client_sync_watermark_ms: None,
            },
        )
        .expect("pass 1");
        assert_eq!(first.deleted_items_pruned, 1);
        assert_eq!(first.eagle_deleted_versions_pruned, 3);

        let ids_after_pass1: Vec<String> = db
            .conn()
            .prepare("SELECT eagle_id FROM deleted_items ORDER BY eagle_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            ids_after_pass1,
            vec![
                "HARD_DEFERRED",
                "HARD_OLD",
                "HARD_RECENT_SYNCED",
                "REIMPORTABLE"
            ]
        );

        // Pass 2: Sync-back watermark advances to 5_000, while retention cutoff stays 2_000.
        // - `deleted_items` MUST retain ALL four rows (unmounted library cannot verify absence).
        // - `eagle_deleted_versions` MUST clamp by `effective_cutoff` (2_000):
        //   - HARD_OLD (1_000 < min(2_000, 5_000)) prunes from `eagle_deleted_versions`.
        //   - HARD_RECENT_SYNCED (2_500 >= 2_000, even though 2_500 < 5_000) MUST stay!
        //   - HARD_DEFERRED (1_200, deferred) MUST stay!
        let second = prune_tombstones(
            db.conn_mut(),
            TombstonePruneOptions {
                cutoff_ms: 2_000,
                eagle_sync_back_ms: Some(5_000),
                client_sync_watermark_ms: None,
            },
        )
        .expect("pass 2");
        assert_eq!(second.deleted_items_pruned, 0);
        assert_eq!(second.eagle_deleted_versions_pruned, 1);

        let remaining_deleted: Vec<String> = db
            .conn()
            .prepare("SELECT eagle_id FROM deleted_items ORDER BY eagle_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            remaining_deleted,
            vec![
                "HARD_DEFERRED",
                "HARD_OLD",
                "HARD_RECENT_SYNCED",
                "REIMPORTABLE"
            ]
        );

        let remaining_versions: Vec<String> = db
            .conn()
            .prepare("SELECT eagle_id FROM eagle_deleted_versions ORDER BY eagle_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            remaining_versions,
            vec!["HARD_DEFERRED", "HARD_RECENT_SYNCED"]
        );
    }

    #[test]
    fn tombstone_pruning_on_mounted_eagle_library_checks_disk_absence_before_pruning() {
        let eagle_dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(eagle_dir.path().join("metadata.json"), b"{}").unwrap();
        let images = eagle_dir.path().join("images");
        std::fs::create_dir_all(&images).unwrap();
        // Items still sitting in Eagle's trash (or live in Eagle) still have `<id>.info` on disk.
        std::fs::create_dir_all(images.join("HARD_IN_TRASH.info")).unwrap();
        std::fs::create_dir_all(images.join("SOFT_IN_TRASH.info")).unwrap();
        // HARD_EMPTIED, SOFT_EMPTIED, HARD_DEFERRED_ABSENT, and SOFT_RECENT_ABSENT have no `.info` dir.

        let mut db = PhoenixDb::open_in_memory().expect("open");
        {
            let c = db.conn();
            c.execute(
                "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [eagle_dir.path().to_string_lossy().as_ref()],
            )
            .unwrap();
            c.execute_batch(
                "INSERT INTO schema_meta (key, value) VALUES ('eagle_sync_watermark', '4000');
                 UPDATE schema_meta SET value = '0' WHERE key = 'tombstones_since_ms';
                 INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, trashed_at_ms, suzaku_edited, eagle_extra_json)
                 VALUES
                     (1, 'HARD_IN_TRASH', 'a', 'jpg', 'image', 1, 1, 10, 16, '{\"lastModified\":10}'),
                     (2, 'SOFT_IN_TRASH', 'b', 'jpg', 'image', 1, 1, 10, 0, '{\"lastModified\":20}'),
                     (3, 'HARD_EMPTIED', 'c', 'jpg', 'image', 1, 1, 10, 16, '{\"lastModified\":30}'),
                     (4, 'SOFT_EMPTIED', 'd', 'jpg', 'image', 1, 1, 10, 0, '{\"lastModified\":40}'),
                     (5, 'HARD_DEFERRED_ABSENT', 'e', 'jpg', 'image', 1, 1, 10, 16, '{\"lastModified\":50}'),
                     (6, 'SOFT_RECENT_ABSENT', 'f', 'jpg', 'image', 1, 1, 10, 0, '{\"lastModified\":60}'),
                     (99, 'LIVE_TOP', 'live', 'jpg', 'image', 1, 1, NULL, 0, '{}');
                 DELETE FROM items WHERE id IN (1, 2, 3, 4, 5, 6);
                 UPDATE deleted_items SET deleted_at_ms = 1_000 WHERE eagle_id = 'HARD_IN_TRASH';
                 UPDATE deleted_items SET deleted_at_ms = 1_100 WHERE eagle_id = 'SOFT_IN_TRASH';
                 UPDATE deleted_items SET deleted_at_ms = 1_200 WHERE eagle_id = 'HARD_EMPTIED';
                 UPDATE deleted_items SET deleted_at_ms = 1_300 WHERE eagle_id = 'SOFT_EMPTIED';
                 UPDATE deleted_items SET deleted_at_ms = 1_400 WHERE eagle_id = 'HARD_DEFERRED_ABSENT';
                 UPDATE deleted_items SET deleted_at_ms = 9_000 WHERE eagle_id = 'SOFT_RECENT_ABSENT';
                 CREATE TABLE eagle_sync_deferred_deletions (
                     eagle_id TEXT PRIMARY KEY,
                     item_id INTEGER NOT NULL,
                     deleted_at_ms INTEGER NOT NULL
                 ) WITHOUT ROWID;
                 INSERT INTO eagle_sync_deferred_deletions VALUES ('HARD_DEFERRED_ABSENT', 5, 1400);",
            )
            .expect("seed mounted eagle library");
        }

        let report = prune_tombstones(
            db.conn_mut(),
            TombstonePruneOptions {
                cutoff_ms: 5_000,
                eagle_sync_back_ms: Some(3_000),
                client_sync_watermark_ms: None,
            },
        )
        .expect("prune mounted");

        // Only HARD_EMPTIED and SOFT_EMPTIED are absent on disk AND < effective_cutoff AND not deferred.
        assert_eq!(report.deleted_items_pruned, 2);
        // Versions pruned: HARD_IN_TRASH (synced & < cutoff), SOFT_IN_TRASH (reimportable=1),
        // HARD_EMPTIED (deleted_items pruned), SOFT_EMPTIED (reimportable=1 / deleted_items pruned),
        // SOFT_RECENT_ABSENT (reimportable=1). Only HARD_DEFERRED_ABSENT stays.
        assert_eq!(report.eagle_deleted_versions_pruned, 5);

        let remaining_deleted: Vec<String> = db
            .conn()
            .prepare("SELECT eagle_id FROM deleted_items ORDER BY eagle_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            remaining_deleted,
            vec![
                "HARD_DEFERRED_ABSENT",
                "HARD_IN_TRASH",
                "SOFT_IN_TRASH",
                "SOFT_RECENT_ABSENT"
            ]
        );

        let remaining_versions: Vec<String> = db
            .conn()
            .prepare("SELECT eagle_id FROM eagle_deleted_versions ORDER BY eagle_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(remaining_versions, vec!["HARD_DEFERRED_ABSENT"]);
    }
}
