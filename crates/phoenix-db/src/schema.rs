use phoenix_core::{PhoenixError, Result};
use rusqlite::Connection;

pub const SCHEMA_VERSION: u32 = 27;
pub const MIGRATION_0001_INIT: &str = include_str!("../migrations/0001_init.sql");
pub const MIGRATION_0002_SORT_INDEXES: &str = include_str!("../migrations/0002_sort_indexes.sql");
pub const MIGRATION_0003_DELETED_ITEMS: &str = include_str!("../migrations/0003_deleted_items.sql");
pub const MIGRATION_0004_PERF_INDEXES: &str = include_str!("../migrations/0004_perf_indexes.sql");
pub const MIGRATION_0005_FILTER_INDEXES: &str =
    include_str!("../migrations/0005_filter_indexes.sql");
pub const MIGRATION_0006_SUZAKU_EDITED: &str = include_str!("../migrations/0006_suzaku_edited.sql");
pub const MIGRATION_0007_ITEM_EDITS: &str = include_str!("../migrations/0007_item_edits.sql");
pub const MIGRATION_0008_SYNC_RECOVERABLE_TRASH: &str =
    include_str!("../migrations/0008_sync_recoverable_trash.sql");

pub const MIGRATION_0009_PALETTE_KEYS: &str = include_str!("../migrations/0009_palette_keys.sql");
pub const MIGRATION_0010_MOBILE_UNDO: &str = include_str!("../migrations/0010_mobile_undo.sql");
pub const MIGRATION_0011_FUNSCRIPT_LINKS: &str =
    include_str!("../migrations/0011_funscript_links.sql");
pub const MIGRATION_0012_TAG_RECEIPTS: &str = include_str!("../migrations/0012_tag_receipts.sql");

const MIGRATION_0013_SEARCH_PLANS: &str = include_str!("../migrations/0013_search_plans.sql");
const MIGRATION_0014_PRUNE_REDUNDANT_INDEXES: &str =
    include_str!("../migrations/0014_prune_redundant_indexes.sql");
const MIGRATION_0015_TAGS_NAME_NOCASE: &str =
    include_str!("../migrations/0015_tags_name_nocase.sql");
const MIGRATION_0016_ACTIVE_BLAKE3_INDEX: &str =
    include_str!("../migrations/0016_active_blake3_index.sql");
const MIGRATION_0017_DESKTOP_UNDO_JOURNAL: &str =
    include_str!("../migrations/0017_desktop_undo_journal.sql");
const MIGRATION_0018_ITEM_COMMENTS: &str = include_str!("../migrations/0018_item_comments.sql");
const MIGRATION_0019_PHASH_INDEXES: &str = include_str!("../migrations/0019_phash_indexes.sql");
const MIGRATION_0020_SECONDARY_INDEXES: &str =
    include_str!("../migrations/0020_secondary_indexes.sql");
const MIGRATION_0021_FOLDERS_COVER_ITEM_INDEX: &str =
    include_str!("../migrations/0021_folders_cover_item_index.sql");
const MIGRATION_0022_ITEM_EXIF: &str = include_str!("../migrations/0022_item_exif.sql");
const MIGRATION_0023_ITEM_OCR: &str = include_str!("../migrations/0023_item_ocr.sql");
const MIGRATION_0024_ITEM_OCR_PERF: &str = include_str!("../migrations/0024_item_ocr_perf.sql");
const MIGRATION_0025_ITEM_GPS_EXIF: &str = include_str!("../migrations/0025_item_gps_exif.sql");
const MIGRATION_0026_TAG_HIERARCHY: &str = include_str!("../migrations/0026_tag_hierarchy.sql");
const MIGRATION_0027_FUNSCRIPT_POOL: &str = include_str!("../migrations/0027_funscript_pool.sql");
pub const ITEMS_FTS_TRIGGERS: &str = include_str!("items_fts_triggers.sql");

/// A failed or interrupted cache import can leave a partial catalog with
/// maintenance suspended. Rebuild and re-enable indexing atomically. A
/// failure leaves the missing triggers as the signal to retry on open.
pub(crate) fn ensure_items_fts(conn: &mut Connection) -> Result<()> {
    fn ready(conn: &Connection) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT COUNT(*) = 3 FROM sqlite_master WHERE type='trigger'
             AND name IN ('items_fts_ai', 'items_fts_ad', 'items_fts_au')",
            [],
            |r| r.get(0),
        )
    }
    let storage = |e| PhoenixError::Storage(format!("restore search after bulk adoption: {e}"));
    if ready(conn).map_err(storage)? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(storage)?;
    if !ready(&tx).map_err(storage)? {
        tx.execute_batch("INSERT INTO items_fts(items_fts) VALUES ('rebuild');")
            .and_then(|()| tx.execute_batch(ITEMS_FTS_TRIGGERS))
            .map_err(storage)?;
    }
    tx.commit().map_err(storage)
}

const DEFAULT_BUSY_TIMEOUT_MS: u32 = 5_000;
/// Large libraries (1.5M+ rows) take 15 s and more to upgrade from v5 (the trash backfill
/// rewrites every page that holds a trashed row; the sync index scans the table), and a cold
/// Windows disk several times that. A second process (e.g. `phoenixd` and `suzaku` starting
/// together) waits this long for the first one's migration instead of failing with SQLITE_BUSY;
/// once it gets the lock it re-reads the version and finds nothing left to do.
const MIGRATION_BUSY_TIMEOUT_MS: u32 = 600_000;

/// `schema_meta` key set once migration 0006 has settled trash ownership (the one-off "existing
/// trash is the user's" backfill ran, or the column was already there and it was skipped), so
/// a replay never marks later Eagle-mirrored trash as the user's.
const TRASH_BACKFILL_MARKER: &str = "suzaku_edited_trash_backfilled";

/// How long switching a database to WAL mode keeps retrying `SQLITE_BUSY`.
///
/// Two processes switching a fresh database to WAL at the same moment (or another connection
/// holding `BEGIN IMMEDIATE` on a rollback-journal database) get `SQLITE_BUSY` at once, without
/// the busy handler running: those *quick refusals* are retried for up to `quick_deadline` (on a
/// loaded machine the other opener's switch and first migration can take seconds). An attempt
/// that itself waited (`slow_attempt` or more, i.e. the busy handler ran out) means another
/// process holds a lock that does not go away (e.g. an old build of the daemon with a reader
/// open): the open then gives up `locked_deadline` after the *first* such attempt began, not
/// after the open began, so a single descheduled attempt late in a long run of quick retries
/// does not end the open at once. Once a database is in WAL mode the setting persists and the
/// switch succeeds at once. None of this ever runs on the UI thread: every library open is on a
/// worker.
struct WalRetry {
    quick_deadline: std::time::Duration,
    locked_deadline: std::time::Duration,
    slow_attempt: std::time::Duration,
}

impl WalRetry {
    const DEFAULT: WalRetry = WalRetry {
        quick_deadline: std::time::Duration::from_secs(60),
        locked_deadline: std::time::Duration::from_secs(5),
        // A refusal after a real wait takes the whole busy timeout; anything well below it is a
        // quick refusal whose thread was merely descheduled on a loaded machine.
        slow_attempt: std::time::Duration::from_millis(DEFAULT_BUSY_TIMEOUT_MS as u64 * 4 / 5),
    };
}

/// Requests WAL mode (see [`WalRetry`]) and returns the journal mode that is active afterwards.
fn switch_to_wal(conn: &Connection, retry: &WalRetry) -> Result<String> {
    let started = std::time::Instant::now();
    // When the first attempt that really waited for a lock began.
    let mut first_slow: Option<std::time::Instant> = None;
    loop {
        let attempt = std::time::Instant::now();
        match conn.query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0)) {
            Ok(mode) => return Ok(mode),
            Err(rusqlite::Error::SqliteFailure(err, msg))
                if err.code == rusqlite::ErrorCode::DatabaseBusy =>
            {
                if attempt.elapsed() >= retry.slow_attempt {
                    first_slow.get_or_insert(attempt);
                }
                let expired = started.elapsed() >= retry.quick_deadline
                    || first_slow.is_some_and(|t| t.elapsed() >= retry.locked_deadline);
                if expired {
                    let e = rusqlite::Error::SqliteFailure(err, msg);
                    return Err(PhoenixError::Storage(format!("set journal_mode=WAL: {e}")));
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => {
                return Err(PhoenixError::Storage(format!("set journal_mode=WAL: {e}")));
            }
        }
    }
}

/// Creates a brand-new (empty) database file in INCREMENTAL auto-vacuum mode. Must run before
/// `PRAGMA journal_mode = WAL` so page 1 is created that way without ever needing a full VACUUM.
///
/// Setting the mode opens a write transaction, and other processes opening the same fresh file
/// read, write and sync it at the same time; on a loaded machine one of them can hold a lock past
/// the busy timeout. Only for a file that was empty when this open began, `SQLITE_BUSY` is
/// retried (the lock is let go between attempts) for up to `deadline`, re-reading each time
/// whether the file is still empty: once another opener created it there is nothing left to set.
/// An existing database fails on the first `SQLITE_BUSY` (after the busy timeout), so a lock that
/// does not go away (another connection in `locking_mode = EXCLUSIVE`) ends the open in seconds.
fn set_up_fresh_file(conn: &Connection, deadline: std::time::Duration) -> Result<()> {
    let fresh = conn
        .path()
        .filter(|path| !path.is_empty())
        .and_then(|path| std::fs::metadata(path).ok())
        .is_some_and(|meta| meta.len() == 0);
    let attempt = || -> std::result::Result<(), (&'static str, rusqlite::Error)> {
        let pages: i64 = conn
            .query_row("PRAGMA page_count;", [], |row| row.get(0))
            .map_err(|e| ("read PRAGMA page_count", e))?;
        if pages == 0 {
            let mode: i64 = conn
                .query_row("PRAGMA auto_vacuum;", [], |row| row.get(0))
                .map_err(|e| ("read PRAGMA auto_vacuum", e))?;
            if mode != 2 {
                conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
                    .map_err(|e| ("set auto_vacuum=INCREMENTAL", e))?;
            }
        }
        Ok(())
    };
    let started = std::time::Instant::now();
    loop {
        match attempt() {
            Err((_, rusqlite::Error::SqliteFailure(err, _)))
                if fresh
                    && err.code == rusqlite::ErrorCode::DatabaseBusy
                    && started.elapsed() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => {
                return other.map_err(|(what, e)| PhoenixError::Storage(format!("{what}: {e}")));
            }
        }
    }
}

/// Configures SQLite pragmas for durable multi-process access.
///
/// Sets `busy_timeout` first so a connection opened while another process (the
/// `phoenixd` daemon, the desktop app or the CLI) holds a lock waits instead of
/// failing at once. Then requests `WAL` mode, reads back the active journal mode,
/// and escalates to `synchronous = FULL` if the filesystem/volume degrades out of
/// WAL. WAL lets readers in other processes run while one writer commits; SQLite
/// serialises writers itself.
pub fn configure_connection(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!("PRAGMA busy_timeout = {DEFAULT_BUSY_TIMEOUT_MS};"))
        .map_err(|e| PhoenixError::Storage(format!("set busy_timeout: {e}")))?;

    set_up_fresh_file(conn, WalRetry::DEFAULT.quick_deadline)?;

    let active_mode = switch_to_wal(conn, &WalRetry::DEFAULT)?;

    let sync_pragma = if active_mode.eq_ignore_ascii_case("wal") {
        "PRAGMA synchronous = NORMAL;"
    } else {
        "PRAGMA synchronous = FULL;"
    };

    let analysis_limit = crate::maintenance::DEFAULT_ANALYSIS_LIMIT;
    conn.execute_batch(&format!(
        "{sync_pragma}
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         PRAGMA analysis_limit = {analysis_limit};"
    ))
    .map_err(|e| PhoenixError::Storage(format!("configure sqlite pragmas: {e}")))
}

/// Applies schema migrations transactionally using `PRAGMA user_version`.
pub fn run_migrations(conn: &mut Connection) -> Result<()> {
    let current: u32 = conn
        .query_row("PRAGMA user_version;", [], |row| row.get(0))
        .map_err(|e| PhoenixError::Storage(format!("read PRAGMA user_version: {e}")))?;

    if current >= SCHEMA_VERSION {
        return repair_mobile_undo(conn);
    }

    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {MIGRATION_BUSY_TIMEOUT_MS};"
    ))
    .map_err(|e| PhoenixError::Storage(format!("set migration busy_timeout: {e}")))?;
    let outcome = apply_migrations(conn);
    let _ = conn.execute_batch(&format!("PRAGMA busy_timeout = {DEFAULT_BUSY_TIMEOUT_MS};"));
    outcome?;
    // Guarded one-time VACUUM transition for pre-v14 databases (outside the migration tx).
    // Fresh DBs are already INCREMENTAL from `configure_connection`; large or busy DBs defer
    // cleanly to background daemon maintenance so opening never stalls unexpectedly.
    match crate::maintenance::ensure_incremental_auto_vacuum(
        conn,
        crate::maintenance::VacuumTransitionOptions::for_migration(),
    ) {
        Ok(crate::maintenance::VacuumTransition::Vacuumed {
            pages_before,
            pages_after,
            page_size,
        }) => {
            tracing::info!(
                pages_before,
                pages_after,
                reclaimed_bytes = pages_before.saturating_sub(pages_after) * page_size,
                "transitioned upgraded database to auto_vacuum=INCREMENTAL"
            );
        }
        Ok(
            crate::maintenance::VacuumTransition::AlreadyIncremental
            | crate::maintenance::VacuumTransition::EnabledOnEmpty,
        ) => {}
        Ok(deferred) => {
            tracing::debug!(?deferred, "deferred incremental auto_vacuum transition");
        }
        Err(error) => {
            tracing::warn!(%error, "auto_vacuum transition failed; will retry during maintenance");
        }
    }
    Ok(())
}

/// Moves Eagle `comments` that earlier imports kept inside `items.eagle_extra_json` into
/// `item_comments`, and drops the key from the stored JSON. Only rows whose JSON mentions the
/// key are read (Eagle sets it on very few items).
fn backfill_0018_item_comments(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = tx
            .prepare(
                "SELECT id, eagle_extra_json FROM items
                 WHERE eagle_extra_json LIKE '%\"comments\"%'",
            )
            .map_err(|e| PhoenixError::Storage(format!("prepare comments backfill: {e}")))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| PhoenixError::Storage(format!("read comments backfill: {e}")))?;
        rows.collect::<rusqlite::Result<_>>()
            .map_err(|e| PhoenixError::Storage(format!("read comments backfill: {e}")))?
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    for (id, raw) in rows {
        let Ok(item_id) = u32::try_from(id) else {
            continue;
        };
        let item_id = phoenix_core::ItemId(item_id);
        let Some((rest, comments)) = crate::comments::split_eagle_comments(&raw, item_id, now)
        else {
            continue;
        };
        crate::comments::replace_from_eagle(tx, item_id, &comments)?;
        tx.execute(
            "UPDATE items SET eagle_extra_json = ?2 WHERE id = ?1",
            rusqlite::params![id, rest],
        )
        .map_err(|e| PhoenixError::Storage(format!("strip moved comments: {e}")))?;
    }
    Ok(())
}

/// A database that already says v10 may still hold the first shape of the undo tables
/// (`state`, `total` only: development builds that ran an earlier 0010). The version check
/// cannot tell, so the last column of the current shape is looked for and the idempotent step
/// replayed when it is missing. Two cheap catalog reads for a database that is in shape.
fn repair_mobile_undo(conn: &mut Connection) -> Result<()> {
    let table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table'
                           AND name = 'mobile_batches')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| PhoenixError::Storage(format!("look for mobile_batches: {e}")))?;
    if !table {
        return Ok(());
    }
    if column_exists(conn, "mobile_batches", "updated")? {
        return Ok(());
    }
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {MIGRATION_BUSY_TIMEOUT_MS};"
    ))
    .map_err(|e| PhoenixError::Storage(format!("set migration busy_timeout: {e}")))?;
    let outcome = (|| {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| PhoenixError::Storage(format!("begin repair tx: {e}")))?;
        // Re-checked under the write lock: another process may have repaired it meanwhile.
        if !column_exists(&tx, "mobile_batches", "updated")? {
            apply_0010_mobile_undo(&tx)?;
        }
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit repair tx: {e}")))
    })();
    let _ = conn.execute_batch(&format!("PRAGMA busy_timeout = {DEFAULT_BUSY_TIMEOUT_MS};"));
    outcome
}

fn apply_migrations(conn: &mut Connection) -> Result<()> {
    // IMMEDIATE takes the write lock up front, and the version is re-read inside the
    // transaction, so two processes opening an older database at once migrate it only once.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| PhoenixError::Storage(format!("begin migration tx: {e}")))?;
    let current: u32 = tx
        .query_row("PRAGMA user_version;", [], |row| row.get(0))
        .map_err(|e| PhoenixError::Storage(format!("re-read PRAGMA user_version: {e}")))?;

    if current >= SCHEMA_VERSION {
        return Ok(());
    }

    if current < 1 {
        tx.execute_batch(MIGRATION_0001_INIT)
            .map_err(|e| PhoenixError::Storage(format!("apply migration 0001_init: {e}")))?;
    }

    if current < 2 {
        tx.execute_batch(MIGRATION_0002_SORT_INDEXES).map_err(|e| {
            PhoenixError::Storage(format!("apply migration 0002_sort_indexes: {e}"))
        })?;
    }

    if current < 3 {
        tx.execute_batch(MIGRATION_0003_DELETED_ITEMS)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0003_deleted_items: {e}"))
            })?;
    }

    if current < 4 {
        tx.execute_batch(MIGRATION_0004_PERF_INDEXES).map_err(|e| {
            PhoenixError::Storage(format!("apply migration 0004_perf_indexes: {e}"))
        })?;
    }

    if current < 5 {
        tx.execute_batch(MIGRATION_0005_FILTER_INDEXES)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0005_filter_indexes: {e}"))
            })?;
    }

    // 0006 is checked against what is actually there, whatever `user_version` says: a database
    // from the image-edits dev branch is at v6 without `suzaku_edited`, and one from an early
    // dev build has the column but not the trash backfill. Everything in it is idempotent.
    apply_0006_suzaku_edited(&tx)?;

    if current < 7 {
        tx.execute_batch(MIGRATION_0007_ITEM_EDITS)
            .map_err(|e| PhoenixError::Storage(format!("apply migration 0007_item_edits: {e}")))?;
    }

    if current < 8 {
        apply_0008_sync_recoverable_trash(&tx)?;
    }

    if current < 9 {
        apply_0009_palette_keys(&tx)?;
    }

    // Checked against what is there whatever `user_version` says: a v9 database that ran the
    // daemon's runtime-created undo tables has them in the old shape.
    apply_0010_mobile_undo(&tx)?;

    if current < 11 {
        tx.execute_batch(MIGRATION_0011_FUNSCRIPT_LINKS)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0011_funscript_links: {e}"))
            })?;
    }
    if current < 12 {
        tx.execute_batch(MIGRATION_0012_TAG_RECEIPTS).map_err(|e| {
            PhoenixError::Storage(format!("apply migration 0012_tag_receipts: {e}"))
        })?;
    }

    if current < 13 {
        tx.execute_batch(MIGRATION_0013_SEARCH_PLANS)
            .and_then(|()| tx.execute_batch(ITEMS_FTS_TRIGGERS))
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0013_search_plans: {e}"))
            })?;
    }

    if current < 14 {
        tx.execute_batch(MIGRATION_0014_PRUNE_REDUNDANT_INDEXES)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0014_prune_redundant_indexes: {e}"))
            })?;
    }

    if current < 15 {
        tx.execute_batch(MIGRATION_0015_TAGS_NAME_NOCASE)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0015_tags_name_nocase: {e}"))
            })?;
    }

    if current < 16 {
        tx.execute_batch(MIGRATION_0016_ACTIVE_BLAKE3_INDEX)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0016_active_blake3_index: {e}"))
            })?;
    }

    if current < 17 {
        tx.execute_batch(MIGRATION_0017_DESKTOP_UNDO_JOURNAL)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0017_desktop_undo_journal: {e}"))
            })?;
    }

    if current < 18 {
        tx.execute_batch(MIGRATION_0018_ITEM_COMMENTS)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0018_item_comments: {e}"))
            })?;
        backfill_0018_item_comments(&tx)?;
    }

    if current < 19 {
        tx.execute_batch(MIGRATION_0019_PHASH_INDEXES)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0019_phash_indexes: {e}"))
            })?;
    }

    if current < 20 {
        tx.execute_batch(MIGRATION_0020_SECONDARY_INDEXES)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0020_secondary_indexes: {e}"))
            })?;
    }

    if current < 21 {
        tx.execute_batch(MIGRATION_0021_FOLDERS_COVER_ITEM_INDEX)
            .map_err(|e| {
                PhoenixError::Storage(format!(
                    "apply migration 0021_folders_cover_item_index: {e}"
                ))
            })?;
    }

    if current < 22 {
        tx.execute_batch(MIGRATION_0022_ITEM_EXIF)
            .map_err(|e| PhoenixError::Storage(format!("apply migration 0022_item_exif: {e}")))?;
    }

    if current < 23 {
        tx.execute_batch(MIGRATION_0023_ITEM_OCR)
            .map_err(|e| PhoenixError::Storage(format!("apply migration 0023_item_ocr: {e}")))?;
    }

    if current < 24 {
        tx.execute_batch(MIGRATION_0024_ITEM_OCR_PERF)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0024_item_ocr_perf: {e}"))
            })?;
    }

    if current < 25 {
        apply_0025_item_gps_exif(&tx)?;
    }

    if current < 26 {
        apply_0026_tag_hierarchy(&tx)?;
    }

    if current < 27 {
        tx.execute_batch(MIGRATION_0027_FUNSCRIPT_POOL)
            .map_err(|e| {
                PhoenixError::Storage(format!("apply migration 0027_funscript_pool: {e}"))
            })?;
    }

    tx.execute(
        "INSERT INTO schema_meta (key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [SCHEMA_VERSION.to_string()],
    )
    .map_err(|e| PhoenixError::Storage(format!("record schema version: {e}")))?;
    tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
        .map_err(|e| PhoenixError::Storage(format!("set PRAGMA user_version: {e}")))?;

    tx.commit()
        .map_err(|e| PhoenixError::Storage(format!("commit migration tx: {e}")))
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    // `table` is one of our own constant names, never user input.
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| PhoenixError::Storage(format!("read table_info({table}): {e}")))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| PhoenixError::Storage(format!("read table_info({table}): {e}")))?;
    while let Some(row) = rows
        .next()
        .map_err(|e| PhoenixError::Storage(format!("read table_info({table}): {e}")))?
    {
        if row.get::<_, String>(1).is_ok_and(|name| name == column) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Migration 0006, safe to run on a database in any state. `ADD COLUMN` with a constant default
/// is O(1) (no row is rewritten); the backfill only touches trashed rows, found through the
/// partial `idx_items_trashed`, and runs only in the run that adds the column (marker in
/// `schema_meta`).
pub(crate) fn apply_0006_suzaku_edited(conn: &Connection) -> Result<()> {
    let fail = |step: &str, e: rusqlite::Error| {
        PhoenixError::Storage(format!("apply migration 0006_suzaku_edited ({step}): {e}"))
    };
    let started = std::time::Instant::now();
    // The "existing trash is the user's" backfill belongs to the run that adds the column: only
    // then is every trashed row's origin unknowable (a pre-v6 database, or the image-edits dev
    // branch's v6). A database that already has the column also has trash the Eagle sync
    // mirrored (mask 0), which a replay of this step must never claim for the user: that would
    // stop Eagle restores from being mirrored and make the rows purgeable. So when the column
    // is already there, only the marker is written.
    let added_column = !column_exists(conn, "items", "suzaku_edited")?;
    if added_column {
        conn.execute_batch(
            "ALTER TABLE items ADD COLUMN suzaku_edited INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(|e| fail("add column", e))?;
    }
    let backfilled: bool = conn
        .query_row(
            "SELECT 1 FROM schema_meta WHERE key = ?1",
            [TRASH_BACKFILL_MARKER],
            |_| Ok(()),
        )
        .map(|()| true)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(false),
            other => Err(other),
        })
        .map_err(|e| fail("read backfill marker", e))?;
    if !backfilled {
        // Rows the sync flagged missing (32) keep their own state.
        let marked = if added_column {
            // Before this backfill nothing could tell an Eagle trash from a Suzaku one, and
            // the Eagle sync used to leave trash alone.
            conn.execute(
                "UPDATE items SET suzaku_edited = suzaku_edited | 16
                 WHERE trashed_at_ms IS NOT NULL AND (suzaku_edited & 48) = 0",
                [],
            )
            .map_err(|e| fail("trash backfill", e))?
        } else {
            0
        };
        conn.execute(
            "INSERT OR IGNORE INTO schema_meta (key, value) VALUES (?1, '1')",
            [TRASH_BACKFILL_MARKER],
        )
        .map_err(|e| fail("record backfill marker", e))?;
        tracing::info!(
            marked,
            added_column,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "migration 0006: trash ownership"
        );
    }
    conn.execute_batch(MIGRATION_0006_SUZAKU_EDITED)
        .map_err(|e| fail("trigger", e))
}

/// Migration 0008, safe to replay: the column is added only when missing, the rest is
/// `IF NOT EXISTS` / `DROP IF EXISTS`.
pub(crate) fn apply_0008_sync_recoverable_trash(conn: &Connection) -> Result<()> {
    let fail = |e: rusqlite::Error| {
        PhoenixError::Storage(format!("apply migration 0008_sync_recoverable_trash: {e}"))
    };
    let started = std::time::Instant::now();
    if !column_exists(conn, "deleted_items", "reimportable")? {
        conn.execute_batch(
            "ALTER TABLE deleted_items ADD COLUMN reimportable INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(fail)?;
    }
    conn.execute_batch(MIGRATION_0008_SYNC_RECOVERABLE_TRASH)
        .map_err(fail)?;
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "migration 0008 applied"
    );
    Ok(())
}

/// Migration 0009: the indexed colour-filter keys on `item_palettes`. The columns are added
/// only when missing, so replaying migrations over a newer database is harmless.
pub(crate) fn apply_0009_palette_keys(conn: &Connection) -> Result<()> {
    let fail = |e: rusqlite::Error| {
        PhoenixError::Storage(format!("apply migration 0009_palette_keys: {e}"))
    };
    for column in ["exact_bin", "hue_bucket"] {
        if !column_exists(conn, "item_palettes", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE item_palettes ADD COLUMN {column} INTEGER;"
            ))
            .map_err(fail)?;
        }
    }
    conn.execute_batch(MIGRATION_0009_PALETTE_KEYS)
        .map_err(fail)
}

/// Migration 0025: persistent GPS EXIF coordinates on `item_exif`. The columns are added only
/// when missing so replaying migrations over a newer database is always harmless.
pub(crate) fn apply_0025_item_gps_exif(conn: &Connection) -> Result<()> {
    let fail = |e: rusqlite::Error| {
        PhoenixError::Storage(format!("apply migration 0025_item_gps_exif: {e}"))
    };
    for (column, ddl) in [
        ("gps_lat", "REAL"),
        ("gps_lon", "REAL"),
        ("gps_alt_m", "REAL"),
        ("gps_probed", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !column_exists(conn, "item_exif", column)? {
            conn.execute_batch(&format!("ALTER TABLE item_exif ADD COLUMN {column} {ddl};"))
                .map_err(fail)?;
        }
    }
    conn.execute_batch(MIGRATION_0025_ITEM_GPS_EXIF)
        .map_err(fail)
}

/// Migration 0026: nullable `parent_id` foreign key and index on `tags` for parent-child tag
/// trees. The column is added only when missing so replaying migrations over a newer database is
/// always harmless.
pub(crate) fn apply_0026_tag_hierarchy(conn: &Connection) -> Result<()> {
    let fail = |e: rusqlite::Error| {
        PhoenixError::Storage(format!("apply migration 0026_tag_hierarchy: {e}"))
    };
    if !column_exists(conn, "tags", "parent_id")? {
        conn.execute_batch(
            "ALTER TABLE tags ADD COLUMN parent_id INTEGER REFERENCES tags(id) ON DELETE SET NULL;",
        )
        .map_err(fail)?;
    }
    conn.execute_batch(MIGRATION_0026_TAG_HIERARCHY)
        .map_err(fail)
}

/// Migration 0010: the phone's undo history. Safe to replay and to run over the tables the
/// daemon used to create at run time (which lack `state` and `total`).
pub(crate) fn apply_0010_mobile_undo(conn: &Connection) -> Result<()> {
    let fail = |e: rusqlite::Error| {
        PhoenixError::Storage(format!("apply migration 0010_mobile_undo: {e}"))
    };
    conn.execute_batch(MIGRATION_0010_MOBILE_UNDO)
        .map_err(fail)?;
    // The tables may have predated this migration: every batch they hold was committed whole.
    for (column, ddl) in [
        ("state", "TEXT NOT NULL DEFAULT 'complete'"),
        ("total", "INTEGER NOT NULL DEFAULT 0"),
        ("planned", "INTEGER NOT NULL DEFAULT 0"),
        ("done", "INTEGER NOT NULL DEFAULT 0"),
        ("skipped", "INTEGER NOT NULL DEFAULT 0"),
        ("error", "TEXT"),
        ("action", "TEXT NOT NULL DEFAULT ''"),
        ("updated", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !column_exists(conn, "mobile_batches", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE mobile_batches ADD COLUMN {column} {ddl};"
            ))
            .map_err(fail)?;
        }
    }
    // Old batches have no running total: count their rows once (the daemon only ever kept a
    // handful, and the index on `batch` is the primary key).
    conn.execute(
        "UPDATE mobile_batches SET total = (SELECT count(*) FROM mobile_inverse WHERE batch = id),
                planned = (SELECT count(*) FROM mobile_inverse WHERE batch = id),
                done = (SELECT count(*) FROM mobile_inverse WHERE batch = id),
                updated = applied
         WHERE total = 0 AND planned = 0",
        [],
    )
    .map_err(fail)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_and_upgraded_libraries_seek_to_the_fts_segment_and_folder_sibling() {
        let mut conn = Connection::open_in_memory().unwrap();
        run_migrations(&mut conn).unwrap();
        let plan = |db: &Connection, sql| -> String {
            db.query_row(sql, [10, 20], |row| row.get(3)).unwrap()
        };
        let segment = "EXPLAIN QUERY PLAN DELETE FROM items_fts_data WHERE id>=? AND id<=?";
        let sibling = "EXPLAIN QUERY PLAN SELECT id FROM folders
                       WHERE parent_id IS ?1 AND name=?2 COLLATE NOCASE ORDER BY sort_order,id LIMIT 1";
        assert!(plan(&conn, segment).contains("INTEGER PRIMARY KEY"));
        assert!(plan(&conn, sibling).contains("idx_folders_parent_name"));
        for (sample, expected) in [("2", "1048576"), ("245069", "245069")] {
            conn.execute_batch(
                "PRAGMA user_version=12;
                 DELETE FROM sqlite_stat1 WHERE tbl='items_fts_data';",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sqlite_stat1(tbl,idx,stat) VALUES('items_fts_data',NULL,?1)",
                [sample],
            )
            .unwrap();
            conn.execute_batch("ANALYZE sqlite_schema;").unwrap();
            run_migrations(&mut conn).unwrap();
            let actual: String = conn
                .query_row(
                    "SELECT stat FROM sqlite_stat1 WHERE tbl='items_fts_data'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(actual, expected);
            let query = plan(&conn, segment);
            assert!(query.contains("INTEGER PRIMARY KEY"), "{query}");
        }
    }

    #[test]
    fn rewriting_unchanged_text_does_not_create_fts_segments() {
        let mut conn = Connection::open_in_memory().unwrap();
        run_migrations(&mut conn).unwrap();
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
             VALUES (1, 'A', 'sunflower', 'png', 'image', 3, 3);",
        )
        .unwrap();
        let changes = conn.total_changes();
        conn.execute(
            "UPDATE items SET name=name,tags_text=tags_text,seen=1 WHERE id=1",
            [],
        )
        .unwrap();
        assert_eq!(conn.total_changes() - changes, 1);
        conn.execute("UPDATE items SET name='bluebell' WHERE id=1", [])
            .unwrap();
        let count = |term: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH ?1",
                [term],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(count("sunflower"), 0);
        assert_eq!(count("bluebell"), 1);
    }

    #[test]
    fn migrating_to_v6_marks_existing_trash_as_suzaku_owned() {
        // A genuine v5 database: migrations 1..=5 only (later migrations add objects that
        // cannot be rewound piecemeal).
        let mut conn = Connection::open_in_memory().expect("open");
        for sql in [
            MIGRATION_0001_INIT,
            MIGRATION_0002_SORT_INDEXES,
            MIGRATION_0003_DELETED_ITEMS,
            MIGRATION_0004_PERF_INDEXES,
            MIGRATION_0005_FILTER_INDEXES,
        ] {
            conn.execute_batch(sql).expect("apply early migration");
        }
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                trashed_at_ms)
             VALUES (1, 'E1', 'live', 'jpg', 'image', 0, 0, NULL),
                    (2, 'E2', 'trashed', 'jpg', 'image', 0, 0, 5);
             INSERT INTO schema_meta (key, value) VALUES ('schema_version', '5');
             PRAGMA user_version = 5;",
        )
        .expect("a v5 database");
        run_migrations(&mut conn).expect("migrate 5 -> 6");
        let masks: Vec<i64> = conn
            .prepare("SELECT suzaku_edited FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, rusqlite::Error>>()
            .unwrap();
        assert_eq!(masks, vec![0, 16]);
        // The trigger is back: a later rename is tracked.
        conn.execute("UPDATE items SET name = 'x' WHERE id = 1", [])
            .unwrap();
        let mask: i64 = conn
            .query_row("SELECT suzaku_edited FROM items WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(mask, 1);
    }

    fn v5_database() -> Connection {
        let conn = Connection::open_in_memory().expect("open");
        for sql in [
            MIGRATION_0001_INIT,
            MIGRATION_0002_SORT_INDEXES,
            MIGRATION_0003_DELETED_ITEMS,
            MIGRATION_0004_PERF_INDEXES,
            MIGRATION_0005_FILTER_INDEXES,
        ] {
            conn.execute_batch(sql).expect("apply early migration");
        }
        conn
    }

    fn mask(conn: &Connection, id: i64) -> i64 {
        conn.query_row("SELECT suzaku_edited FROM items WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .expect("mask")
    }

    #[test]
    fn a_v6_database_from_the_image_edits_dev_branch_migrates_to_the_current_schema() {
        // That branch's own 0006 created `item_edits` and set user_version 6, with no
        // `suzaku_edited` column. Trusting the version used to skip 0006 and fail 0008 with
        // "no such column: suzaku_edited", so the library would not open.
        let mut conn = v5_database();
        conn.execute_batch(MIGRATION_0007_ITEM_EDITS)
            .expect("its item_edits");
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                trashed_at_ms)
             VALUES (1, 'E1', 'live', 'jpg', 'image', 0, 0, NULL),
                    (2, 'E2', 'trashed', 'jpg', 'image', 0, 0, 5);
             INSERT INTO item_edits (item_id, turns, updated_at_ms) VALUES (1, 1, 7);
             INSERT INTO schema_meta (key, value) VALUES ('schema_version', '6');
             PRAGMA user_version = 6;",
        )
        .expect("a dev-branch v6 database");
        run_migrations(&mut conn).expect("the dev database must open");
        assert_eq!(mask(&conn, 1), 0);
        assert_eq!(mask(&conn, 2), 16, "pre-existing trash is the user's");
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let turns: i64 = conn
            .query_row("SELECT turns FROM item_edits WHERE item_id = 1", [], |r| {
                r.get(0)
            })
            .expect("its edits survive");
        assert_eq!(turns, 1);
        // The tombstone flag column and the trigger exist, and tracking works.
        conn.execute("UPDATE items SET name = 'x' WHERE id = 1", [])
            .unwrap();
        assert_eq!(mask(&conn, 1), 1);
        conn.execute("DELETE FROM items WHERE id = 2", []).unwrap();
    }

    #[test]
    fn a_database_that_already_has_the_column_never_gets_the_trash_backfill() {
        // Owner decision: no real user database was ever at v6-v8 without the backfill, so a
        // database that already has `suzaku_edited` is never backfilled: its trash may include
        // Eagle trash the sync mirrored (mask 0), which is not the user's.
        let mut conn = v5_database();
        conn.execute_batch(
            "ALTER TABLE items ADD COLUMN suzaku_edited INTEGER NOT NULL DEFAULT 0;
             INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                trashed_at_ms, suzaku_edited)
             VALUES (1, 'E1', 'eagle trash', 'jpg', 'image', 0, 0, 5, 0),
                    (2, 'E2', 'flagged missing', 'jpg', 'image', 0, 0, 5, 32),
                    (3, 'E3', 'live', 'jpg', 'image', 0, 0, NULL, 0);
             INSERT INTO schema_meta (key, value) VALUES ('schema_version', '6');
             PRAGMA user_version = 6;",
        )
        .expect("a v6 database with the column");
        run_migrations(&mut conn).expect("migrate");
        assert_eq!(mask(&conn, 1), 0, "not claimed for the user");
        assert_eq!(mask(&conn, 2), 32);
        assert_eq!(mask(&conn, 3), 0);
        let marker: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                [TRASH_BACKFILL_MARKER],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker, 1, "settled, so a replay stays inert too");
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                trashed_at_ms, suzaku_edited)
             VALUES (4, 'E4', 'eagle trash 2', 'jpg', 'image', 0, 0, 9, 0);
             PRAGMA user_version = 6;",
        )
        .unwrap();
        run_migrations(&mut conn).expect("replay");
        assert_eq!(mask(&conn, 4), 0);
    }

    #[test]
    fn a_real_v8_database_keeps_eagle_mirrored_trash_unowned_when_upgrading_to_v9() {
        // Built from the migration SQL exactly as it shipped at 6e613fd (embedded as fixtures),
        // not through the current helpers: that era's 0006 had no backfill marker, so the
        // marker is absent from a genuine v8 database.
        let mut conn = v5_database();
        for sql in [
            include_str!("fixtures/v8_0006_suzaku_edited.sql"),
            include_str!("fixtures/v8_0007_item_edits.sql"),
            include_str!("fixtures/v8_0008_sync_recoverable_trash.sql"),
        ] {
            conn.execute_batch(sql).expect("6e613fd-era migration");
        }
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                trashed_at_ms, suzaku_edited)
             VALUES (1, 'E1', 'eagle trash', 'jpg', 'image', 0, 0, 5, 0),
                    (2, 'E2', 'user trash', 'jpg', 'image', 0, 0, 5, 16),
                    (3, 'E3', 'flagged missing', 'jpg', 'image', 0, 0, 5, 32),
                    (4, 'E4', 'live', 'jpg', 'image', 0, 0, NULL, 0);
             INSERT INTO schema_meta (key, value) VALUES ('schema_version', '8');
             PRAGMA user_version = 8;",
        )
        .expect("a v8 database");
        let marker_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_meta WHERE key = ?1",
                [TRASH_BACKFILL_MARKER],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker_before, 0, "a v8 database has no backfill marker");
        run_migrations(&mut conn).expect("migrate 8 -> 9");
        assert_eq!(
            mask(&conn, 1),
            0,
            "Eagle trash the sync mirrored stays unowned"
        );
        assert_eq!(mask(&conn, 2), 16);
        assert_eq!(mask(&conn, 3), 32);
        assert_eq!(mask(&conn, 4), 0);
        // Hard-deleting the Eagle-mirrored row leaves a re-importable tombstone.
        conn.execute("DELETE FROM items WHERE id = 1", []).unwrap();
        let reimportable: i64 = conn
            .query_row(
                "SELECT reimportable FROM deleted_items WHERE eagle_id = 'E1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reimportable, 1);
    }

    #[test]
    fn replaying_migrations_over_a_current_database_is_harmless() {
        let mut conn = Connection::open_in_memory().expect("open");
        run_migrations(&mut conn).expect("migrate");
        for rewound in [5, 6, 7] {
            conn.execute_batch(&format!("PRAGMA user_version = {rewound};"))
                .unwrap();
            run_migrations(&mut conn)
                .unwrap_or_else(|e| panic!("replay from v{rewound} failed: {e}"));
        }
    }

    #[test]
    fn the_trash_backfill_walks_only_the_trashed_partial_index() {
        let conn = v5_database();
        conn.execute_batch(
            "ALTER TABLE items ADD COLUMN suzaku_edited INTEGER NOT NULL DEFAULT 0;",
        )
        .unwrap();
        let plan: String = conn
            .prepare(
                "EXPLAIN QUERY PLAN UPDATE items SET suzaku_edited = suzaku_edited | 16
                 WHERE trashed_at_ms IS NOT NULL AND (suzaku_edited & 48) = 0",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(plan.contains("idx_items_trashed"), "full scan: {plan}");
    }

    #[test]
    fn two_processes_opening_an_old_database_both_succeed() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("old.db");
        {
            let conn = Connection::open(&path).expect("open");
            configure_connection(&conn).expect("configure");
            for sql in [
                MIGRATION_0001_INIT,
                MIGRATION_0002_SORT_INDEXES,
                MIGRATION_0003_DELETED_ITEMS,
                MIGRATION_0004_PERF_INDEXES,
                MIGRATION_0005_FILTER_INDEXES,
            ] {
                conn.execute_batch(sql).expect("early migration");
            }
            conn.execute_batch("PRAGMA user_version = 5;").unwrap();
        }
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut conn = Connection::open(&path).expect("open");
                    configure_connection(&conn).expect("configure");
                    run_migrations(&mut conn)
                })
            })
            .collect();
        for h in handles {
            h.join()
                .expect("thread")
                .expect("the waiting opener must not fail");
        }
    }

    #[test]
    fn run_migrations_restores_default_busy_timeout_and_skips_redundant_writes() {
        let mut conn = Connection::open_in_memory().expect("open in-memory");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");
        let timeout: u32 = conn
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .expect("busy_timeout");
        assert_eq!(timeout, DEFAULT_BUSY_TIMEOUT_MS);
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("user_version");
        assert_eq!(version, SCHEMA_VERSION);
        // Second call is an immediate no-op.
        run_migrations(&mut conn).expect("idempotent migrate");
    }

    #[test]
    fn migration_v4_creates_covering_active_sort_index_used_by_snapshot_query() {
        let mut conn = Connection::open_in_memory().expect("open in-memory");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN
                 SELECT i.id, i.width, i.height
                 FROM items i
                 WHERE i.trashed_at_ms IS NULL
                 ORDER BY i.created_at_ms DESC, i.id DESC",
                [],
                |r| r.get::<_, String>(3),
            )
            .expect("query plan");
        assert!(
            plan.contains("COVERING INDEX idx_items_active_created_cov"),
            "expected covering index scan, got: {plan}"
        );
        let fav_plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN
                 SELECT i.id, i.width, i.height
                 FROM items i
                 WHERE i.trashed_at_ms IS NULL AND i.favourite != 0
                 ORDER BY i.created_at_ms DESC, i.id DESC",
                [],
                |r| r.get::<_, String>(3),
            )
            .expect("fav query plan");
        assert!(
            fav_plan.contains("COVERING INDEX idx_items_active_fav")
                && !fav_plan.contains("TEMP B-TREE"),
            "expected covering fav index without temp sort, got: {fav_plan}"
        );
    }

    #[test]
    fn migrating_to_v9_adds_empty_indexed_palette_keys() {
        let mut conn = Connection::open_in_memory().expect("open");
        for sql in [
            MIGRATION_0001_INIT,
            MIGRATION_0002_SORT_INDEXES,
            MIGRATION_0003_DELETED_ITEMS,
            MIGRATION_0004_PERF_INDEXES,
            MIGRATION_0005_FILTER_INDEXES,
        ] {
            conn.execute_batch(sql).expect("apply earlier migration");
        }
        apply_0006_suzaku_edited(&conn).expect("0006");
        conn.execute_batch(MIGRATION_0007_ITEM_EDITS).expect("0007");
        apply_0008_sync_recoverable_trash(&conn).expect("0008");
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
             VALUES (1, 'E1', 'a', 'jpg', 'image', 0, 0);
             INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
             VALUES (1, 0, 255, 0, 0, 0.9, 90);
             INSERT INTO schema_meta (key, value) VALUES ('schema_version', '8');
             PRAGMA user_version = 8;",
        )
        .expect("a v8 database");
        run_migrations(&mut conn).expect("migrate 8 -> 9");
        let (exact, hue): (Option<i64>, Option<i64>) = conn
            .query_row("SELECT exact_bin, hue_bucket FROM item_palettes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .expect("new columns");
        assert_eq!(
            (exact, hue),
            (None, None),
            "filled later by the desktop app"
        );
        let indexes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
                   AND name IN ('idx_item_palettes_exact_bin', 'idx_item_palettes_hue_bucket')",
                [],
                |r| r.get(0),
            )
            .expect("indexes");
        assert_eq!(indexes, 2);
    }
    /// The undo tables exactly as the daemon used to create them at run time.
    const OLD_RUNTIME_UNDO_TABLES: &str = "
        CREATE TABLE mobile_batches(
            id TEXT PRIMARY KEY, field TEXT NOT NULL, applied INTEGER NOT NULL
        ) WITHOUT ROWID;
        CREATE TABLE mobile_inverse(
            batch TEXT NOT NULL REFERENCES mobile_batches(id) ON DELETE CASCADE,
            item INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            previous INTEGER, PRIMARY KEY(batch,item)
        ) WITHOUT ROWID;
        CREATE INDEX mobile_inverse_item ON mobile_inverse(item);";

    fn v9_database() -> Connection {
        let conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        for sql in [
            MIGRATION_0001_INIT,
            MIGRATION_0002_SORT_INDEXES,
            MIGRATION_0003_DELETED_ITEMS,
            MIGRATION_0004_PERF_INDEXES,
            MIGRATION_0005_FILTER_INDEXES,
        ] {
            conn.execute_batch(sql).expect("apply earlier migration");
        }
        apply_0006_suzaku_edited(&conn).expect("0006");
        conn.execute_batch(MIGRATION_0007_ITEM_EDITS).expect("0007");
        apply_0008_sync_recoverable_trash(&conn).expect("0008");
        apply_0009_palette_keys(&conn).expect("0009");
        conn.execute_batch(
            "INSERT INTO schema_meta (key, value) VALUES ('schema_version', '9');
             PRAGMA user_version = 9;",
        )
        .expect("a v9 database");
        conn
    }

    #[test]
    fn migrating_to_v10_adopts_the_undo_tables_the_daemon_created_at_run_time() {
        let mut conn = v9_database();
        conn.execute_batch(OLD_RUNTIME_UNDO_TABLES)
            .expect("old tables");
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
             VALUES (1, 'E1', 'a', 'jpg', 'image', 0, 0), (2, 'E2', 'b', 'jpg', 'image', 0, 0);
             INSERT INTO mobile_batches VALUES ('batch-old', 'favourite', 55);
             INSERT INTO mobile_inverse VALUES ('batch-old', 1, 0), ('batch-old', 2, NULL);",
        )
        .expect("an old batch");
        run_migrations(&mut conn).expect("migrate 9 -> 10");
        let (state, total): (String, i64) = conn
            .query_row(
                "SELECT state, total FROM mobile_batches WHERE id = 'batch-old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("old batch row");
        assert_eq!((state.as_str(), total), ("complete", 2));
        let (planned, done, updated): (i64, i64, i64) = conn
            .query_row(
                "SELECT planned, done, updated FROM mobile_batches WHERE id = 'batch-old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("progress columns");
        assert_eq!((planned, done, updated), (2, 2, 55));
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        // Replaying the step (a second process, a newer database) changes nothing.
        apply_0010_mobile_undo(&conn).expect("replay");
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM mobile_inverse", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn a_dev_database_with_the_first_v10_shape_gains_the_progress_columns() {
        let mut conn = v9_database();
        conn.execute_batch(
            "CREATE TABLE mobile_batches (
                 id TEXT PRIMARY KEY, field TEXT NOT NULL, applied INTEGER NOT NULL,
                 state TEXT NOT NULL DEFAULT 'complete', total INTEGER NOT NULL DEFAULT 0
             ) WITHOUT ROWID;
             INSERT INTO mobile_batches VALUES ('batch-a', 'seen', 9, 'running', 4);",
        )
        .expect("first v10 shape");
        run_migrations(&mut conn).expect("migrate 9 -> 10");
        assert_first_shape_was_widened(&conn);
    }

    /// The review's probe: a development database that an earlier 0010 already moved to v10, so
    /// the version check alone would skip the widening.
    #[test]
    fn a_database_already_at_v10_with_the_first_shape_is_repaired_on_open() {
        let mut conn = v9_database();
        conn.execute_batch(
            "CREATE TABLE mobile_batches (
                 id TEXT PRIMARY KEY, field TEXT NOT NULL, applied INTEGER NOT NULL,
                 state TEXT NOT NULL DEFAULT 'complete', total INTEGER NOT NULL DEFAULT 0
             ) WITHOUT ROWID;
             INSERT INTO mobile_batches VALUES ('batch-a', 'seen', 9, 'running', 4);
             UPDATE schema_meta SET value = '10' WHERE key = 'schema_version';
             PRAGMA user_version = 10;",
        )
        .expect("a v10 database with the first shape");
        run_migrations(&mut conn).expect("open");
        assert_first_shape_was_widened(&conn);
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        // Opening again changes nothing.
        run_migrations(&mut conn).expect("reopen");
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM mobile_batches", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    fn assert_first_shape_was_widened(conn: &Connection) {
        let (state, action, error): (String, String, Option<String>) = conn
            .query_row("SELECT state, action, error FROM mobile_batches", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .expect("row");
        assert_eq!(
            (state.as_str(), action.as_str(), error),
            ("running", "", None)
        );
    }

    #[test]
    fn migrating_to_v10_creates_indexed_undo_tables_that_cascade_item_deletes() {
        let mut conn = v9_database();
        run_migrations(&mut conn).expect("migrate 9 -> 10");
        conn.execute_batch(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
             VALUES (1, 'E1', 'a', 'jpg', 'image', 0, 0);
             INSERT INTO mobile_batches (id, field, applied, state, total)
             VALUES ('b', 'seen', 5, 'running', 1);
             INSERT INTO mobile_inverse VALUES ('b', 1, 0);",
        )
        .expect("a batch");
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN DELETE FROM mobile_inverse WHERE item = 1",
                [],
                |r| r.get::<_, String>(3),
            )
            .expect("plan");
        assert!(plan.contains("mobile_inverse_item"), "{plan}");
        conn.execute("DELETE FROM items WHERE id = 1", [])
            .expect("a purge cascades into the undo rows");
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM mobile_inverse", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    // --- the WAL switch's retry deadlines ---------------------------------------------------

    use std::time::{Duration, Instant};

    /// A rollback-journal database file (WAL not switched on yet) and a connection to it with
    /// the given busy timeout.
    fn rollback_db(tag: &str, busy_ms: u32) -> (std::path::PathBuf, Connection) {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-wal-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let seed = Connection::open(&path).unwrap();
        seed.execute_batch("CREATE TABLE t (a); INSERT INTO t VALUES (1);")
            .unwrap();
        let mode: String = seed
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete", "a rollback-journal database");
        drop(seed);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!("PRAGMA busy_timeout = {busy_ms};"))
            .unwrap();
        (path, conn)
    }

    /// Setting `auto_vacuum` on a fresh file opens a write transaction. Another process opening
    /// the same file can hold the write lock longer than the busy timeout on a loaded machine:
    /// the open retries until it is free instead of failing with "database is locked".
    #[test]
    fn a_fresh_open_waits_for_another_openers_write_lock_past_the_default_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.db");
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let hold = Duration::from_millis(u64::from(DEFAULT_BUSY_TIMEOUT_MS) + 1_000);
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&released);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(hold);
            flag.store(true, std::sync::atomic::Ordering::Release);
            other.execute_batch("COMMIT;").unwrap();
        });
        let conn = Connection::open(&path).unwrap();
        configure_connection(&conn).expect("waited for the other opener");
        assert!(released.load(std::sync::atomic::Ordering::Acquire));
        releaser.join().unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"), "{mode}");
    }

    /// Only a fresh file retries a busy lock: an existing database held by a connection in
    /// `locking_mode = EXCLUSIVE` (a lock that does not go away) fails after one busy timeout.
    #[test]
    fn an_existing_database_held_exclusively_fails_fast_without_the_fresh_file_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held.db");
        let holder = Connection::open(&path).unwrap();
        holder
            .execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = WAL;
                 CREATE TABLE t (a); INSERT INTO t VALUES (1);",
            )
            .unwrap();
        let _: i64 = holder
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        let conn = Connection::open(&path).unwrap();
        let started = Instant::now();
        let err = configure_connection(&conn).expect_err("the lock never goes away");
        let waited = started.elapsed();
        assert!(err.to_string().contains("page_count"), "{err}");
        assert!(waited < Duration::from_secs(12), "{waited:?}");
        drop(holder);
    }

    /// Quick refusals (a writer holding `BEGIN IMMEDIATE`: SQLite refuses at once, the busy
    /// handler does not run) are retried until their own, longer deadline, not the 5 s one
    /// meant for a lock that does not go away.
    #[test]
    fn a_writer_holding_a_rollback_database_is_retried_past_the_locked_deadline() {
        let (path, conn) = rollback_db("writer", 0);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let hold = Duration::from_millis(900);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(hold);
            writer.execute_batch("COMMIT;").unwrap();
        });
        let retry = WalRetry {
            quick_deadline: Duration::from_secs(30),
            locked_deadline: Duration::from_millis(300),
            slow_attempt: Duration::from_millis(150),
        };
        let started = Instant::now();
        let mode = switch_to_wal(&conn, &retry).expect("retried until the writer finished");
        releaser.join().unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"), "{mode}");
        assert!(
            started.elapsed() >= hold - Duration::from_millis(100),
            "it waited for the writer ({:?}), well past the locked deadline",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A lock that makes the attempt itself wait (a reader on a rollback database) is given up
    /// on `locked_deadline` after the first slow attempt, long before the quick deadline.
    #[test]
    fn a_reader_held_lock_gives_up_about_the_locked_deadline_after_the_first_slow_attempt() {
        let (path, conn) = rollback_db("reader", 300);
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN; SELECT * FROM t;").unwrap();
        let retry = WalRetry {
            quick_deadline: Duration::from_secs(60),
            locked_deadline: Duration::from_millis(900),
            slow_attempt: Duration::from_millis(150),
        };
        let started = Instant::now();
        let err = switch_to_wal(&conn, &retry).expect_err("a reader never lets go");
        let took = started.elapsed();
        assert!(err.to_string().contains("journal_mode"), "{err}");
        assert!(took >= Duration::from_millis(850), "{took:?}");
        assert!(
            took < Duration::from_secs(20),
            "not the quick deadline: {took:?}"
        );
        drop(reader);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The locked deadline counts from the first slow attempt: a long run of quick refusals
    /// followed by one slow attempt must not end the open on the spot.
    #[test]
    fn the_locked_deadline_is_measured_from_the_first_slow_attempt_not_from_the_start() {
        // Generous margins: on a loaded CI host a quick refusal can be descheduled for hundreds
        // of milliseconds, and must still count as quick.
        let (path, conn) = rollback_db("sticky", 1_000);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Instant>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let quick_phase = Duration::from_millis(3_000);
        let holder = std::thread::spawn(move || {
            std::thread::sleep(quick_phase);
            // A reader takes over from the writer: from now on attempts really wait. The reader
            // takes its shared lock before the writer lets go, so no attempt can land in a gap
            // with no lock held and switch the file to WAL. (The writer rolls back: its COMMIT
            // would need the exclusive lock the reader now blocks.)
            let reader = Connection::open(writer.path().unwrap()).unwrap();
            reader.execute_batch("BEGIN; SELECT * FROM t;").unwrap();
            writer.execute_batch("ROLLBACK;").unwrap();
            tx.send(Instant::now()).unwrap();
            // The reader never lets go before the switch gave up.
            let _ = done_rx.recv();
            drop(reader);
        });
        let retry = WalRetry {
            quick_deadline: Duration::from_secs(60),
            locked_deadline: Duration::from_millis(2_500),
            slow_attempt: Duration::from_millis(600),
        };
        // The writer's quick refusals only need to be quicker than a slow attempt; the busy
        // handler of this connection is what makes the reader's attempts slow.
        let result = switch_to_wal(&conn, &retry);
        let reader_since = rx.recv().unwrap();
        let took_after_reader = reader_since.elapsed();
        done_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(result.is_err(), "the reader never lets go");
        // The quick phase already outlasted the locked deadline; the old (sticky) check ended
        // the open right after the first slow attempt (~1 s after the reader appeared).
        assert!(
            took_after_reader >= Duration::from_millis(2_000),
            "the first slow attempt started a fresh locked deadline: {took_after_reader:?}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn v13_file_database(path: &std::path::Path) -> Connection {
        let conn = Connection::open(path).expect("open v13");
        // Explicitly simulate pre-v14 DBs created with auto_vacuum = NONE.
        conn.execute_batch("PRAGMA auto_vacuum = NONE; PRAGMA journal_mode = WAL;")
            .expect("v13 pragmas");
        for sql in [
            MIGRATION_0001_INIT,
            MIGRATION_0002_SORT_INDEXES,
            MIGRATION_0003_DELETED_ITEMS,
            MIGRATION_0004_PERF_INDEXES,
            MIGRATION_0005_FILTER_INDEXES,
        ] {
            conn.execute_batch(sql).expect("apply 0001..0005");
        }
        apply_0006_suzaku_edited(&conn).expect("0006");
        conn.execute_batch(MIGRATION_0007_ITEM_EDITS).expect("0007");
        apply_0008_sync_recoverable_trash(&conn).expect("0008");
        apply_0009_palette_keys(&conn).expect("0009");
        apply_0010_mobile_undo(&conn).expect("0010");
        conn.execute_batch(MIGRATION_0011_FUNSCRIPT_LINKS)
            .expect("0011");
        conn.execute_batch(MIGRATION_0012_TAG_RECEIPTS)
            .expect("0012");
        conn.execute_batch(MIGRATION_0013_SEARCH_PLANS)
            .and_then(|()| conn.execute_batch(ITEMS_FTS_TRIGGERS))
            .expect("0013");
        conn.execute_batch(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('schema_version', '13');
             PRAGMA user_version = 13;",
        )
        .expect("mark v13");
        conn
    }

    #[test]
    fn migration_v14_prunes_redundant_indexes_on_fresh_and_upgraded_dbs_and_enables_incremental_vacuum()
     {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Fresh file-backed database starts directly in INCREMENTAL mode without needing VACUUM.
        let fresh_path = dir.path().join("fresh.db");
        {
            let mut conn = Connection::open(&fresh_path).expect("open fresh");
            configure_connection(&conn).expect("configure fresh");
            assert_eq!(
                crate::maintenance::auto_vacuum_mode(&conn).expect("auto_vacuum"),
                crate::maintenance::AutoVacuumMode::Incremental,
                "fresh DB must enable incremental auto_vacuum before page 1 is written"
            );
            run_migrations(&mut conn).expect("migrate fresh");
            assert_eq!(
                crate::maintenance::auto_vacuum_mode(&conn).expect("auto_vacuum after migrate"),
                crate::maintenance::AutoVacuumMode::Incremental
            );
            let version: u32 = conn
                .query_row("PRAGMA user_version;", [], |r| r.get(0))
                .expect("user_version");
            assert_eq!(version, SCHEMA_VERSION);
            for dropped in [
                "idx_items_created_at",
                "idx_items_name_nocase",
                "idx_items_size_bytes",
                "idx_items_rating",
                "idx_item_palettes_bin",
            ] {
                let exists: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                        [dropped],
                        |r| r.get(0),
                    )
                    .expect("check dropped index");
                assert_eq!(exists, 0, "fresh DB must not keep redundant {dropped}");
            }
        }

        // 2. Existing v13 database with auto_vacuum=NONE upgrades cleanly to v14, drops the 5
        //    redundant indexes, preserves rows, and transitions to auto_vacuum=INCREMENTAL.
        let legacy_path = dir.path().join("legacy_v13.db");
        {
            let conn = v13_file_database(&legacy_path);
            assert_eq!(
                crate::maintenance::auto_vacuum_mode(&conn).expect("v13 mode"),
                crate::maintenance::AutoVacuumMode::None
            );
            let tx = conn.unchecked_transaction().expect("seed tx");
            // Seed enough rows that dropping the 5 redundant v13 item/palette indexes saves
            // more pages than the fixed empty-schema pages added by later migrations (v15..v27).
            for i in 1i64..=1500 {
                tx.execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms, rating, tags_text)
                     VALUES (?1, ?2, ?3, 'jpg', 'image', ?4, 100, 100, ?5, ?5, ?6, '')",
                    rusqlite::params![
                        i,
                        format!("LEG{i:06}"),
                        format!("item_{i:04}"),
                        i * 1024,
                        1_000_000 + i,
                        i % 6
                    ],
                )
                .expect("insert item");
                tx.execute(
                    "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                     VALUES (?1, 0, 200, 30, 40, 0.8, ?2)",
                    rusqlite::params![i, i % 64],
                )
                .expect("insert palette");
            }
            tx.commit().expect("commit seed");
        }

        let pages_before_upgrade: u64 = {
            let conn = Connection::open(&legacy_path).expect("reopen v13");
            crate::maintenance::page_count(&conn).expect("pages before")
        };

        let mut upgraded = Connection::open(&legacy_path).expect("open for upgrade");
        configure_connection(&upgraded).expect("configure upgraded");
        run_migrations(&mut upgraded).expect("upgrade v13 -> v14");

        let version: u32 = upgraded
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(
            crate::maintenance::auto_vacuum_mode(&upgraded).expect("upgraded auto_vacuum"),
            crate::maintenance::AutoVacuumMode::Incremental
        );
        let item_count: i64 = upgraded
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .expect("items preserved");
        assert_eq!(item_count, 1500);
        let palette_count: i64 = upgraded
            .query_row("SELECT COUNT(*) FROM item_palettes", [], |r| r.get(0))
            .expect("palettes preserved");
        assert_eq!(palette_count, 1500);

        let pages_after_upgrade =
            crate::maintenance::page_count(&upgraded).expect("pages after upgrade");
        assert!(
            pages_after_upgrade < pages_before_upgrade,
            "dropping 5 redundant indexes + VACUUM should shrink page_count ({pages_before_upgrade} -> {pages_after_upgrade})"
        );

        for dropped in [
            "idx_items_created_at",
            "idx_items_name_nocase",
            "idx_items_size_bytes",
            "idx_items_rating",
            "idx_item_palettes_bin",
        ] {
            let exists: i64 = upgraded
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [dropped],
                    |r| r.get(0),
                )
                .expect("check dropped");
            assert_eq!(exists, 0, "upgraded DB must drop {dropped}");
        }
        // Replaying from v13 is harmless and idempotent.
        upgraded
            .execute_batch("PRAGMA user_version = 13;")
            .expect("rewind");
        run_migrations(&mut upgraded).expect("replay v13 -> v14");
    }

    #[test]
    fn query_plans_after_v14_index_pruning_do_not_regress() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let explain = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect(sql);
            stmt.query_map(params, |r| r.get::<_, String>(3))
                .expect("plan")
                .map(|r| r.expect("row"))
                .collect::<Vec<_>>()
                .join(" | ")
        };

        // 1. All active sort orders use their covering partial index with zero temp B-trees.
        for (sql, expected_idx) in [
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY created_at_ms DESC, id DESC LIMIT 50",
                "COVERING INDEX idx_items_active_created_cov",
            ),
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY created_at_ms ASC, id ASC LIMIT 50",
                "COVERING INDEX idx_items_active_created_cov",
            ),
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY name COLLATE NOCASE ASC, id ASC LIMIT 50",
                "COVERING INDEX idx_items_active_name_cov",
            ),
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY name COLLATE NOCASE DESC, id DESC LIMIT 50",
                "COVERING INDEX idx_items_active_name_cov",
            ),
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY size_bytes DESC, id DESC LIMIT 50",
                "COVERING INDEX idx_items_active_size_cov",
            ),
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY size_bytes ASC, id ASC LIMIT 50",
                "COVERING INDEX idx_items_active_size_cov",
            ),
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY rating DESC, created_at_ms DESC, id DESC LIMIT 50",
                "COVERING INDEX idx_items_active_rating_cov",
            ),
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY rating ASC, created_at_ms ASC, id ASC LIMIT 50",
                "COVERING INDEX idx_items_active_rating_cov",
            ),
            (
                "SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY modified_at_ms DESC, id DESC LIMIT 50",
                "COVERING INDEX idx_items_active_modified_cov",
            ),
        ] {
            let plan = explain(sql, &[]);
            assert!(
                plan.contains(expected_idx) && !plan.contains("TEMP B-TREE"),
                "query regressed:\n  sql: {sql}\n  plan: {plan}"
            );
        }

        // 2. GET /api/sync/delta scans both active and trashed items by (modified_at_ms, id)
        //    and MUST keep using `idx_items_modified_at` without a temp B-tree.
        let delta_plan = explain(
            "SELECT i.id FROM items i WHERE (i.modified_at_ms, i.id) > (?1, ?2) ORDER BY i.modified_at_ms ASC, i.id ASC LIMIT 100",
            &[&1000i64, &0i64],
        );
        assert!(
            delta_plan.contains("idx_items_modified_at") && !delta_plan.contains("TEMP B-TREE"),
            "sync_delta regressed: {delta_plan}"
        );

        // 3. Palette bin lookup uses `idx_item_palettes_bin_ratio` as a covering index (ratio +
        //    rank + item_id are all in the WITHOUT ROWID secondary index).
        let palette_plan = explain(
            "SELECT cp.item_id FROM item_palettes cp
             WHERE (cp.rank = 0 OR (CASE WHEN cp.ratio > 1.0 THEN cp.ratio / 100.0 ELSE cp.ratio END) >= 0.10)
               AND cp.oklab_bin IN (?1, ?2)",
            &[&12i64, &34i64],
        );
        assert!(
            palette_plan.contains("COVERING INDEX idx_item_palettes_bin_ratio")
                && !palette_plan.contains("SCAN cp"),
            "palette query regressed: {palette_plan}"
        );
    }

    #[test]
    fn migration_v18_moves_eagle_comments_out_of_the_extra_json() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");
        // Rewind to a v17 database that kept Eagle comments inside `eagle_extra_json`.
        conn.execute_batch(
            r#"DROP TABLE item_comments_fts; DROP TABLE item_comment_tombstones; DROP TABLE item_comments;
               PRAGMA user_version = 17;
               INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, eagle_extra_json)
               VALUES (1, 'A', 'a', 'png', 'image', 0, 0,
                       '{"comments":[{"id":"C1","x":1,"y":2,"width":3,"height":4,"annotation":"hat"}],"lastModified":9}'),
                      (2, 'B', 'b', 'png', 'image', 0, 0, '{"lastModified":9}');"#,
        )
        .expect("simulate v17");
        run_migrations(&mut conn).expect("upgrade v17 -> v18");
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        let extra: Vec<String> = conn
            .prepare("SELECT eagle_extra_json FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            extra,
            vec![r#"{"lastModified":9}"#, r#"{"lastModified":9}"#]
        );
        let comments = crate::comments::list_comments(&conn, phoenix_core::ItemId(1)).unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].text, "hat");
        assert_eq!(
            crate::comments::search_item_ids(&conn, "hat").unwrap(),
            vec![1]
        );
        let edited: i64 = conn
            .query_row("SELECT suzaku_edited FROM items WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(edited & crate::comments::EDIT_COMMENTS, 0);
    }

    #[test]
    fn migration_v15_tags_name_nocase_index_covers_case_insensitive_tag_lookups() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let explain = |conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect(sql);
            stmt.query_map(params, |r| r.get::<_, String>(3))
                .expect("plan")
                .map(|r| r.expect("row"))
                .collect::<Vec<_>>()
                .join(" | ")
        };

        // 1. Fresh DB without sqlite_stat1.
        let plan = explain(
            &conn,
            "SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE",
            &[&"landscape"],
        );
        assert!(
            plan.contains("SEARCH tags USING COVERING INDEX idx_tags_name_nocase (name=?)")
                && !plan.contains("SCAN tags"),
            "expected covering index seek without stats, got: {plan}"
        );

        // 2. Populated DB with ANALYZE / sqlite_stat1.
        for i in 1..=200 {
            conn.execute(
                "INSERT INTO tags (id, name) VALUES (?1, ?2)",
                rusqlite::params![i, format!("Tag_{i:04}")],
            )
            .expect("insert tag");
        }
        conn.execute_batch("ANALYZE;").expect("analyze");
        let plan_with_stats = explain(
            &conn,
            "SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE",
            &[&"tag_0042"],
        );
        assert!(
            plan_with_stats
                .contains("SEARCH tags USING COVERING INDEX idx_tags_name_nocase (name=?)")
                && !plan_with_stats.contains("SCAN tags"),
            "expected covering index seek with stats, got: {plan_with_stats}"
        );

        let rows: Vec<i64> = conn
            .prepare("SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE")
            .unwrap()
            .query_map(["tag_0042"], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows, vec![42]);

        // 3. Upgrading from a v14 database creates the index and bumps user_version to the latest.
        conn.execute_batch("DROP INDEX idx_tags_name_nocase; PRAGMA user_version = 14;")
            .expect("simulate v14");
        run_migrations(&mut conn).expect("upgrade v14 -> latest");
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        let plan_upgraded = explain(
            &conn,
            "SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE",
            &[&"tag_0042"],
        );
        assert!(
            plan_upgraded
                .contains("SEARCH tags USING COVERING INDEX idx_tags_name_nocase (name=?)")
                && !plan_upgraded.contains("SCAN tags"),
            "expected covering index seek after upgrade, got: {plan_upgraded}"
        );
    }

    #[test]
    fn migration_v16_active_blake3_index_covers_content_hash_queries() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let explain = |conn: &Connection, sql: &str| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect(sql);
            let params: &[&dyn rusqlite::ToSql] = if sql.contains("?1") {
                &[&[0u8; 32] as &dyn rusqlite::ToSql]
            } else {
                &[]
            };
            stmt.query_map(params, |r| r.get::<_, String>(3))
                .expect("plan")
                .map(|r| r.expect("row"))
                .collect::<Vec<_>>()
                .join(" | ")
        };
        // The assistant's and the desktop's duplicate grouping, and dedupe by hash.
        let queries = [
            "SELECT GROUP_CONCAT(id) FROM items
             WHERE blake3_hash IS NOT NULL AND trashed_at_ms IS NULL
             GROUP BY blake3_hash HAVING COUNT(*) > 1 ORDER BY MIN(id) LIMIT 200",
            "SELECT blake3_hash FROM items
             WHERE trashed_at_ms IS NULL AND blake3_hash IS NOT NULL
             GROUP BY blake3_hash HAVING COUNT(*) >= 2 ORDER BY COUNT(*) DESC LIMIT 5",
            "SELECT id FROM items WHERE blake3_hash = ?1 AND trashed_at_ms IS NULL",
            "SELECT id FROM items WHERE trashed_at_ms IS NULL AND blake3_hash = ?1",
        ];
        let assert_covering = |conn: &Connection, phase: &str| {
            for sql in queries {
                let plan = explain(conn, sql);
                assert!(
                    plan.contains("COVERING INDEX idx_items_active_blake3")
                        && !plan.contains("SCAN items"),
                    "[{phase}] expected a covering idx_items_active_blake3 seek for {sql}, got: {plan}"
                );
            }
        };
        assert_covering(&conn, "fresh");
        let old: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'idx_items_blake3'",
                [],
                |r| r.get(0),
            )
            .expect("old index");
        assert_eq!(old, 0, "idx_items_blake3 is superseded");

        // With statistics: active and trashed rows, some sharing a hash.
        for i in 1..=600i64 {
            let hash = if i % 7 == 0 {
                vec![7u8; 32]
            } else {
                i.to_le_bytes().repeat(4)
            };
            let trashed = (i % 5 == 0).then_some(1_i64);
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                    blake3_hash, trashed_at_ms)
                 VALUES (?1, ?2, 'n', 'png', 'image', 0, 0, ?3, ?4)",
                rusqlite::params![i, format!("E{i:04}"), hash, trashed],
            )
            .expect("insert item");
        }
        conn.execute_batch("ANALYZE;").expect("analyze");
        assert_covering(&conn, "stats");
        // Only active items group: multiples of 7 that are not multiples of 5.
        let group: String = conn
            .query_row(queries[0], [], |r| r.get(0))
            .expect("duplicate group");
        let expected = (1..=600).filter(|i| i % 7 == 0 && i % 5 != 0).count();
        assert_eq!(group.split(',').count(), expected);

        // Upgrading a v15 database swaps the index and bumps user_version.
        conn.execute_batch(
            "DROP INDEX idx_items_active_blake3;
             CREATE INDEX idx_items_blake3 ON items (blake3_hash) WHERE blake3_hash IS NOT NULL;
             PRAGMA user_version = 15;",
        )
        .expect("simulate v15");
        run_migrations(&mut conn).expect("upgrade v15 -> v16");
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        assert_covering(&conn, "upgraded");
    }

    #[test]
    fn migration_v17_creates_the_desktop_undo_journal_and_upgrades_a_v16_database() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");
        let insert = |conn: &Connection| {
            conn.execute(
                "INSERT INTO desktop_undo_journal (stack, pos, label, undo_json, redo_json)
                 VALUES ('undo', 1, 'Rating', '[]', '[]')",
                [],
            )
        };
        insert(&conn).expect("journal row");
        let bad = conn.execute(
            "INSERT INTO desktop_undo_journal (stack, pos, label, undo_json, redo_json)
             VALUES ('sideways', 2, 'x', '[]', '[]')",
            [],
        );
        assert!(bad.is_err(), "the stack column only takes undo / redo");

        // A v16 database (no journal) gets the table on the next open.
        conn.execute_batch("DROP TABLE desktop_undo_journal; PRAGMA user_version = 16;")
            .expect("simulate v16");
        run_migrations(&mut conn).expect("upgrade v16 -> v17");
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        insert(&conn).expect("journal row after upgrade");
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id FROM desktop_undo_journal WHERE stack = 'undo' ORDER BY pos",
                [],
                |r| r.get(3),
            )
            .expect("plan");
        assert!(plan.contains("idx_desktop_undo_journal_stack"), "{plan}");
    }

    #[test]
    fn migration_v20_creates_secondary_indexes_and_upgrades_a_v19_database() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);

        for g in 1..=20i64 {
            conn.execute(
                "INSERT INTO tag_groups (id, name, color_hex, collapsed_by_default)
                 VALUES (?1, ?2, '#8e8e93', 0)",
                rusqlite::params![g, format!("Group_{g:02}")],
            )
            .expect("insert tag group");
        }
        for t in 1..=200i64 {
            let group_id = (t % 20) + 1;
            conn.execute(
                "INSERT INTO tags (id, name, group_id) VALUES (?1, ?2, ?3)",
                rusqlite::params![t, format!("tag_{t:03}"), group_id],
            )
            .expect("insert tag");
        }
        for f in 1..=200i64 {
            conn.execute(
                "INSERT INTO folders (id, name, modified_at_ms, sort_order, pinned)
                 VALUES (?1, ?2, ?3, ?1, 0)",
                rusqlite::params![f, format!("Folder_{f:03}"), f * 100],
            )
            .expect("insert folder");
        }
        conn.execute_batch("ANALYZE;").expect("analyze");

        let explain = |conn: &Connection, sql: &str| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare explain");
            stmt.query_map([], |r| r.get::<_, String>(3))
                .expect("query explain")
                .map(|r| r.expect("explain row"))
                .collect::<Vec<_>>()
                .join(" | ")
        };

        let assert_plans = |conn: &Connection, phase: &str| {
            let cases: &[(&str, &str, bool)] = &[
                (
                    "SELECT name FROM tags WHERE group_id = 1 ORDER BY name",
                    "COVERING INDEX idx_tags_group_id",
                    true,
                ),
                (
                    "SELECT group_id, name FROM tags WHERE group_id IS NOT NULL ORDER BY group_id, name",
                    "COVERING INDEX idx_tags_group_id",
                    true,
                ),
                (
                    "SELECT id FROM tag_groups WHERE name = 'group_05' COLLATE NOCASE",
                    "COVERING INDEX idx_tag_groups_name_nocase",
                    true,
                ),
                (
                    "SELECT id FROM folders ORDER BY modified_at_ms DESC, id DESC LIMIT 20",
                    "idx_folders_modified_at_id",
                    true,
                ),
                (
                    "SELECT id FROM folders WHERE name = 'Folder_010' LIMIT 2",
                    "COVERING INDEX idx_folders_name",
                    true,
                ),
                (
                    "SELECT id FROM folders WHERE name = 'folder_010' COLLATE NOCASE LIMIT 2",
                    "COVERING INDEX idx_folders_name_nocase",
                    true,
                ),
            ];
            for (sql, expected_idx, forbid_temp_btree) in cases {
                let plan = explain(conn, sql);
                assert!(
                    plan.contains(expected_idx),
                    "[{phase}] expected {expected_idx} for `{sql}`, got: {plan}"
                );
                if *forbid_temp_btree {
                    assert!(
                        !plan.contains("USE TEMP B-TREE"),
                        "[{phase}] unexpected temp B-tree sort for `{sql}`, got: {plan}"
                    );
                }
            }
        };

        assert_plans(&conn, "fresh");

        // Simulate a v19 database missing the v20 secondary indexes, then upgrade.
        conn.execute_batch(
            "DROP INDEX idx_tags_group_id;
             DROP INDEX idx_tag_groups_name_nocase;
             DROP INDEX idx_folders_modified_at_id;
             DROP INDEX idx_folders_name;
             DROP INDEX idx_folders_name_nocase;
             UPDATE schema_meta SET value = '19' WHERE key = 'schema_version';
             PRAGMA user_version = 19;",
        )
        .expect("simulate v19");
        run_migrations(&mut conn).expect("upgrade v19 -> v20");
        let upgraded: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("upgraded version");
        assert_eq!(upgraded, SCHEMA_VERSION);
        conn.execute_batch("ANALYZE;").expect("analyze upgraded");
        assert_plans(&conn, "upgraded");
    }

    #[test]
    fn migration_v21_folders_cover_item_index_and_delete_plan_uses_index() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        const { assert!(SCHEMA_VERSION >= 21) };

        for i in 1..=50i64 {
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, 'img', 'png', 'image', 0, 0)",
                rusqlite::params![i, format!("COV{i:05}")],
            )
            .expect("insert item");
        }
        for f in 1..=400i64 {
            let cover = (f <= 25).then_some(f);
            conn.execute(
                "INSERT INTO folders (id, name, modified_at_ms, sort_order, cover_item_id, pinned)
                 VALUES (?1, ?2, ?1, ?1, ?3, 0)",
                rusqlite::params![f, format!("Folder_{f:03}"), cover],
            )
            .expect("insert folder");
        }
        conn.execute_batch("ANALYZE;").expect("analyze");

        let explain_query_plan = |conn: &Connection, sql: &str| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare explain");
            stmt.query_map([], |r| r.get::<_, String>(3))
                .expect("query explain")
                .map(|r| r.expect("explain row"))
                .collect::<Vec<_>>()
                .join(" | ")
        };

        let assert_cover_index_used = |conn: &Connection, phase: &str| {
            // Direct FK lookup query must seek via the partial cover index (never scan folders).
            let lookup_plan =
                explain_query_plan(conn, "SELECT id FROM folders WHERE cover_item_id = 5");
            assert!(
                lookup_plan.contains("idx_folders_cover_item_id")
                    && !lookup_plan.contains("SCAN folders"),
                "[{phase}] expected idx_folders_cover_item_id lookup, got: {lookup_plan}"
            );

            // Permanent item delete triggers `folders.cover_item_id ON DELETE SET NULL` via
            // `idx_folders_cover_item_id` instead of scanning the full `folders` table.
            let delete_plan = explain_query_plan(conn, "DELETE FROM items WHERE id = 5");
            assert!(
                delete_plan.contains("idx_folders_cover_item_id")
                    && !delete_plan.contains("SCAN folders"),
                "[{phase}] expected DELETE FROM items to seek idx_folders_cover_item_id without scanning folders, got: {delete_plan}"
            );
        };

        assert_cover_index_used(&conn, "fresh");

        // Simulate a v20 database missing the v21 index, then upgrade v20 -> v21.
        conn.execute_batch(
            "DROP INDEX idx_folders_cover_item_id;
             UPDATE schema_meta SET value = '20' WHERE key = 'schema_version';
             PRAGMA user_version = 20;",
        )
        .expect("simulate v20");
        run_migrations(&mut conn).expect("upgrade v20 -> v21");
        let upgraded: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("upgraded version");
        assert_eq!(upgraded, SCHEMA_VERSION);
        conn.execute_batch("ANALYZE;").expect("analyze upgraded");
        assert_cover_index_used(&conn, "upgraded");

        // Verify permanent item delete actually clears `folders.cover_item_id` via ON DELETE SET NULL.
        conn.execute("DELETE FROM items WHERE id = 5", [])
            .expect("delete item 5");
        let cover_after: Option<i64> = conn
            .query_row("SELECT cover_item_id FROM folders WHERE id = 5", [], |r| {
                r.get(0)
            })
            .expect("folder 5");
        assert_eq!(cover_after, None);
    }

    #[test]
    fn migration_v22_item_exif_fresh_upgrade_cascade_and_query_plans() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        const { assert!(SCHEMA_VERSION >= 22) };

        // Seed 200 items: 40 with rich camera EXIF, 160 without EXIF (negative-cached).
        for i in 1..=200i64 {
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, ?3, 'jpg', 'image', ?1, ?1)",
                rusqlite::params![i, format!("EXF{i:05}"), format!("img_{i}")],
            )
            .expect("insert item");
            if i <= 40 {
                let make = if i % 2 == 0 { "SONY" } else { "Canon" };
                let model = if i % 2 == 0 {
                    "ILCE-7M4"
                } else {
                    "Canon EOS R5"
                };
                let label = if i % 2 == 0 {
                    "SONY ILCE-7M4"
                } else {
                    "Canon EOS R5"
                };
                let lens = if i % 3 == 0 {
                    "FE 50mm F1.4 GM"
                } else {
                    "RF 24-70mm F2.8L"
                };
                let iso = 100 * (i % 10 + 1);
                let aperture = 1.4 + (i % 8) as f64 * 0.5;
                let focal = 24.0 + (i % 6) as f64 * 15.0;
                let exposure = 1.0 / (60.0 * (i % 5 + 1) as f64);
                conn.execute(
                    "INSERT INTO item_exif (
                        item_id, file_mtime_ns, file_size, has_exif,
                        camera_make, camera_model, camera_label, lens_model,
                        iso, aperture, focal_length_mm, focal_length_35mm,
                        exposure_secs, exposure_label, taken_at, indexed_at_ms
                     ) VALUES (
                        ?1, 1000, 4096, 1,
                        ?2, ?3, ?4, ?5,
                        ?6, ?7, ?8, ?9,
                        ?10, '1/250 s', '2026-06-15 12:00:00', 1000
                     )",
                    rusqlite::params![
                        i,
                        make,
                        model,
                        label,
                        lens,
                        iso,
                        aperture,
                        focal,
                        focal as i64,
                        exposure
                    ],
                )
                .expect("insert exif");
            } else {
                conn.execute(
                    "INSERT INTO item_exif (item_id, file_mtime_ns, file_size, has_exif, indexed_at_ms)
                     VALUES (?1, 1000, 2048, 0, 1000)",
                    [i],
                )
                .expect("insert negative exif");
            }
        }
        conn.execute_batch("ANALYZE;").expect("analyze");

        let explain = |conn: &Connection, sql: &str| -> String {
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare explain");
            stmt.query_map([], |r| r.get::<_, String>(3))
                .expect("query explain")
                .map(|r| r.expect("explain row"))
                .collect::<Vec<_>>()
                .join(" | ")
        };

        let assert_exif_plans = |conn: &Connection, phase: &str| {
            let cases: &[(&str, &str)] = &[
                (
                    "SELECT item_id FROM item_exif WHERE iso IS NOT NULL AND iso >= 800 AND iso <= 1600",
                    "idx_item_exif_iso",
                ),
                (
                    "SELECT item_id FROM item_exif WHERE aperture IS NOT NULL AND aperture <= 2.85",
                    "idx_item_exif_aperture",
                ),
                (
                    "SELECT item_id FROM item_exif WHERE focal_length_mm IS NOT NULL AND focal_length_mm >= 49.75 AND focal_length_mm <= 85.25",
                    "idx_item_exif_focal",
                ),
                (
                    "SELECT item_id FROM item_exif WHERE exposure_secs IS NOT NULL AND exposure_secs <= 0.01",
                    "idx_item_exif_exposure",
                ),
                (
                    "SELECT item_id FROM item_exif WHERE camera_label IS NOT NULL AND camera_label LIKE '%sony%' ESCAPE '\\'",
                    "idx_item_exif_camera",
                ),
                (
                    "SELECT item_id FROM item_exif WHERE lens_model IS NOT NULL AND lens_model LIKE '%50mm%' ESCAPE '\\'",
                    "idx_item_exif_lens",
                ),
            ];
            for (sql, expected_idx) in cases {
                let plan = explain(conn, sql);
                assert!(
                    plan.contains(expected_idx),
                    "[{phase}] expected {expected_idx} for `{sql}`, got: {plan}"
                );
            }
        };

        assert_exif_plans(&conn, "fresh");

        // Verify ON DELETE CASCADE removes item_exif when an item is deleted.
        conn.execute("DELETE FROM items WHERE id = 1", [])
            .expect("delete item 1");
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item_exif WHERE item_id = 1",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(remaining, 0, "ON DELETE CASCADE must remove item_exif row");

        // Simulate a v21 database without item_exif, then upgrade v21 -> v22.
        conn.execute_batch(
            "DROP TABLE item_exif;
             UPDATE schema_meta SET value = '21' WHERE key = 'schema_version';
             PRAGMA user_version = 21;",
        )
        .expect("simulate v21");
        run_migrations(&mut conn).expect("upgrade v21 -> v22");
        let upgraded: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("upgraded version");
        assert_eq!(upgraded, SCHEMA_VERSION);

        // Re-seed one row and re-verify plans on upgraded schema.
        conn.execute(
            "INSERT INTO item_exif (
                item_id, file_mtime_ns, file_size, has_exif,
                camera_make, camera_model, camera_label, lens_model,
                iso, aperture, focal_length_mm, exposure_secs, indexed_at_ms
             ) VALUES (2, 1000, 4096, 1, 'SONY', 'ILCE-7M4', 'SONY ILCE-7M4', 'FE 50mm', 800, 2.8, 50.0, 0.004, 1000)",
            [],
        )
        .expect("insert upgraded exif");
        conn.execute_batch("ANALYZE;").expect("analyze upgraded");
        assert_exif_plans(&conn, "upgraded");
    }

    #[test]
    fn migration_v23_item_ocr_preserves_items_fts_and_syncs_triggers() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        const { assert!(SCHEMA_VERSION >= 23) };

        // Seed an item and simulate a v22 database (no item_ocr / item_ocr_fts).
        conn.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms)
             VALUES (1, 'OCR01', 'sunset_photo', 'png', 'image', 4096, 1, 1)",
            [],
        )
        .expect("insert item");
        conn.execute_batch(
            "DROP TRIGGER item_ocr_fts_ai;
             DROP TRIGGER item_ocr_fts_ad;
             DROP TRIGGER item_ocr_fts_au;
             DROP TABLE item_ocr_fts;
             DROP TABLE item_ocr;
             UPDATE schema_meta SET value = '22' WHERE key = 'schema_version';
             PRAGMA user_version = 22;",
        )
        .expect("simulate v22");

        let read_items_fts_data = |c: &Connection| -> Vec<(i64, Vec<u8>)> {
            let mut stmt = c
                .prepare("SELECT id, block FROM items_fts_data ORDER BY id")
                .expect("prepare items_fts_data");
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("query items_fts_data")
                .map(|r| r.expect("row"))
                .collect()
        };
        let fts_data_before = read_items_fts_data(&conn);
        run_migrations(&mut conn).expect("upgrade v22 -> v23");
        // Migration v23 must NOT rebuild or modify items_fts rows.
        assert_eq!(
            read_items_fts_data(&conn),
            fts_data_before,
            "v23 migration must not rewrite items_fts_data"
        );

        let fts_name_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH '\"sunset\"'",
                [],
                |r| r.get(0),
            )
            .expect("items_fts intact");
        assert_eq!(fts_name_hits, 1);

        // Verify insert, update, and delete sync triggers on item_ocr -> item_ocr_fts.
        conn.execute(
            "INSERT INTO item_ocr (item_id, file_mtime_ns, file_size, catalog_size, has_text, ocr_text, engine, indexed_at_ms)
             VALUES (1, 100, 4096, 4096, 1, 'NullPointerException in login', 'apple-vision', 1000)",
            [],
        )
        .expect("insert ocr");
        let hits = |term: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM item_ocr_fts WHERE item_ocr_fts MATCH ?1",
                [format!("\"{term}\"")],
                |r| r.get(0),
            )
            .expect("query item_ocr_fts")
        };
        assert_eq!(hits("NullPointer"), 1);

        conn.execute(
            "UPDATE item_ocr SET ocr_text = 'Connection reset by peer' WHERE item_id = 1",
            [],
        )
        .expect("update ocr");
        assert_eq!(hits("NullPointer"), 0);
        assert_eq!(hits("Connection"), 1);

        conn.execute("DELETE FROM item_ocr WHERE item_id = 1", [])
            .expect("delete ocr");
        assert_eq!(hits("Connection"), 0);
    }

    #[test]
    fn migration_v24_item_ocr_perf_compacts_v23_fts_and_uses_partial_covering_index() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        const { assert!(SCHEMA_VERSION >= 24) };

        // Simulate a schema v23 database with unconditional triggers and no partial index.
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_item_ocr_has_text_cover;
             DROP TRIGGER IF EXISTS item_ocr_fts_ai;
             DROP TRIGGER IF EXISTS item_ocr_fts_ad;
             DROP TRIGGER IF EXISTS item_ocr_fts_au;
             DROP TABLE IF EXISTS item_ocr_fts;
             DROP TABLE IF EXISTS item_ocr;
             UPDATE schema_meta SET value = '23' WHERE key = 'schema_version';
             PRAGMA user_version = 23;",
        )
        .expect("reset to v22 state for v23 replay");
        conn.execute_batch(MIGRATION_0023_ITEM_OCR)
            .expect("apply v23 schema");

        // Seed 100 items under v23: 10 with text (Latin + CJK) and 90 textless negative markers.
        let tx = conn.transaction().expect("seed tx");
        for i in 1..=100i64 {
            tx.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, ?3, 'png', 'image', 4096, ?1, ?1)",
                rusqlite::params![i, format!("V23OCR{i:04}"), format!("img_{i}")],
            )
            .expect("insert item");
            let (has_text, text) = if i <= 10 {
                (1i64, format!("ReceiptToken{i} AI 東京"))
            } else {
                (0i64, String::new())
            };
            tx.execute(
                "INSERT INTO item_ocr (item_id, file_mtime_ns, file_size, catalog_size, has_text, ocr_text, engine, indexed_at_ms)
                 VALUES (?1, 100, 4096, 4096, ?2, ?3, 'mock', 1000)",
                rusqlite::params![i, has_text, text],
            )
            .expect("insert v23 ocr");
        }
        tx.commit().expect("commit seed");

        // Under v23, unconditional triggers indexed all 100 rows into item_ocr_fts_docsize.
        let docsize_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM item_ocr_fts_docsize", [], |r| {
                r.get(0)
            })
            .expect("docsize before");
        assert_eq!(docsize_before, 100);

        // Upgrade v23 -> v24.
        run_migrations(&mut conn).expect("upgrade v23 -> v24");
        let upgraded: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("upgraded version");
        assert_eq!(upgraded, SCHEMA_VERSION);

        // Migration v24 compacts item_ocr_fts_docsize down to only the 10 positive rows.
        let docsize_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM item_ocr_fts_docsize", [], |r| {
                r.get(0)
            })
            .expect("docsize after");
        assert_eq!(docsize_after, 10);

        // All positive OCR text remains searchable via FTS5 (>= 3 chars) and LIKE (< 3 chars).
        let fts_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item_ocr_fts WHERE item_ocr_fts MATCH '\"ReceiptToken\"'",
                [],
                |r| r.get(0),
            )
            .expect("fts hits");
        assert_eq!(fts_hits, 10);
        assert_eq!(
            crate::ocr::search_item_ids(&conn, "東京", 50)
                .unwrap()
                .len(),
            10
        );
        assert_eq!(
            crate::ocr::search_item_ids(&conn, "AI", 50).unwrap().len(),
            10
        );

        // Partial covering index is used for < 3-char OCR LIKE queries.
        conn.execute_batch("ANALYZE;").expect("analyze");
        let plan: String = {
            let sql = format!(
                "EXPLAIN QUERY PLAN {}",
                crate::ocr::search_subquery(1, true).replace("?1", "'%AI%'")
            );
            let mut stmt = conn.prepare(&sql).expect("prepare explain");
            stmt.query_map([], |r| r.get::<_, String>(3))
                .expect("query explain")
                .map(|r| r.expect("row"))
                .collect::<Vec<_>>()
                .join(" | ")
        };
        assert!(
            plan.contains("COVERING INDEX idx_item_ocr_has_text_cover"),
            "expected covering partial index after v24 upgrade, got: {plan}"
        );

        // Subsequent negative-marker inserts under v24 add zero docsize rows.
        conn.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms)
             VALUES (101, 'V24NEG', 'blank', 'png', 'image', 4096, 101, 101)",
            [],
        )
        .expect("insert item 101");
        conn.execute(
            "INSERT INTO item_ocr (item_id, file_mtime_ns, file_size, catalog_size, has_text, ocr_text, engine, indexed_at_ms)
             VALUES (101, 100, 4096, 4096, 0, '', 'mock', 1000)",
            [],
        )
        .expect("insert negative 101");
        let docsize_final: i64 = conn
            .query_row("SELECT COUNT(*) FROM item_ocr_fts_docsize", [], |r| {
                r.get(0)
            })
            .expect("docsize final");
        assert_eq!(docsize_final, 10);
    }

    #[test]
    fn migration_v25_item_gps_exif_upgrades_v24_and_uses_partial_gps_index() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        const { assert!(SCHEMA_VERSION >= 25) };

        // Simulate a v24 database with existing item_exif rows (no GPS columns yet).
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_item_exif_gps;
             DROP TABLE IF EXISTS item_exif;
             UPDATE schema_meta SET value = '24' WHERE key = 'schema_version';
             PRAGMA user_version = 24;",
        )
        .expect("reset item_exif to v24");
        conn.execute_batch(MIGRATION_0022_ITEM_EXIF)
            .expect("recreate v22/v24 item_exif");

        let tx = conn.transaction().expect("seed tx");
        for i in 1..=200i64 {
            tx.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, ?3, 'jpg', 'image', 4096, ?1, ?1)",
                rusqlite::params![i, format!("V24GPS{i:04}"), format!("photo_{i}")],
            )
            .expect("insert item");
            tx.execute(
                "INSERT INTO item_exif (item_id, file_mtime_ns, file_size, catalog_size, has_exif, camera_make, camera_model, camera_label, iso, indexed_at_ms)
                 VALUES (?1, 100, 4096, 4096, 1, 'SONY', 'ILCE-7M4', 'SONY ILCE-7M4', 400, 1000)",
                rusqlite::params![i],
            )
            .expect("insert v24 exif");
        }
        tx.commit().expect("commit seed");

        // Upgrade v24 -> v25.
        run_migrations(&mut conn).expect("upgrade v24 -> v25");
        let upgraded: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("upgraded version");
        assert_eq!(upgraded, SCHEMA_VERSION);

        // Existing camera EXIF rows are preserved with gps_probed = 0 so backfill probes them once.
        let row1 = crate::exif::get_item_exif(&conn, phoenix_core::ItemId(1))
            .expect("get")
            .expect("row1");
        assert_eq!(row1.camera_label.as_deref(), Some("SONY ILCE-7M4"));
        assert_eq!(row1.iso, Some(400));
        assert!(!row1.gps_probed);
        assert!(row1.gps_lat.is_none());
        assert!(row1.gps_lon.is_none());

        // Populate GPS on a subset of rows (simulating backfill).
        for i in 1..=20i64 {
            conn.execute(
                "UPDATE item_exif SET gps_lat = ?2, gps_lon = ?3, gps_alt_m = 42.0, gps_probed = 1 WHERE item_id = ?1",
                rusqlite::params![i, 35.0 + (i as f64) * 0.05, 139.0 + (i as f64) * 0.05],
            )
            .expect("set gps");
        }
        conn.execute_batch("ANALYZE;").expect("analyze");

        let explain_filter = |filter: &crate::exif::ExifSqlFilter<'_>| -> String {
            let mut binds = Vec::new();
            let clauses = filter.build_where_clauses("ie", &mut binds);
            let sql = format!(
                "EXPLAIN QUERY PLAN SELECT ie.item_id FROM item_exif ie WHERE {}",
                clauses.join(" AND ")
            );
            let mut stmt = conn.prepare(&sql).expect("prepare explain");
            stmt.query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                r.get::<_, String>(3)
            })
            .expect("query explain")
            .map(|r| r.expect("row"))
            .collect::<Vec<_>>()
            .join(" | ")
        };

        let has_gps_plan = explain_filter(&crate::exif::ExifSqlFilter {
            has_gps: Some(true),
            ..crate::exif::ExifSqlFilter::default()
        });
        assert!(
            has_gps_plan.contains("idx_item_exif_gps"),
            "has:gps query must use partial GPS index, got: {has_gps_plan}"
        );

        let bbox_plan = explain_filter(&crate::exif::ExifSqlFilter {
            gps_bbox: phoenix_core::GeoBbox::new(35.1, 139.1, 35.5, 139.5),
            ..crate::exif::ExifSqlFilter::default()
        });
        assert!(
            bbox_plan.contains("idx_item_exif_gps"),
            "bbox query must use partial GPS index, got: {bbox_plan}"
        );
    }

    #[test]
    fn migration_v26_tag_hierarchy_upgrades_v25_is_idempotent_and_uses_parent_index() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        run_migrations(&mut conn).expect("migrate");

        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        const { assert!(SCHEMA_VERSION >= 26) };

        // Simulate a genuine v25 database where `tags` has only `(id, name, group_id)`.
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP INDEX IF EXISTS idx_tags_parent;
             CREATE TABLE tags_v25 (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE,
                 group_id INTEGER REFERENCES tag_groups(id) ON DELETE SET NULL
             );
             INSERT INTO tag_groups (id, name, color_hex, collapsed_by_default)
             VALUES (1, 'Style', '#14b8a6', 0);
             INSERT INTO tags_v25 (id, name, group_id) VALUES (1, 'lighting', 1);
             INSERT INTO tags_v25 (id, name, group_id) VALUES (2, 'rim_light', 1);
             DROP TABLE tags;
             ALTER TABLE tags_v25 RENAME TO tags;
             CREATE INDEX idx_tags_name_nocase ON tags(name COLLATE NOCASE);
             UPDATE schema_meta SET value = '25' WHERE key = 'schema_version';
             PRAGMA user_version = 25;
             PRAGMA foreign_keys = ON;",
        )
        .expect("simulate v25 tags table");

        // Upgrade v25 -> v26.
        run_migrations(&mut conn).expect("upgrade v25 -> v26");
        let upgraded: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("upgraded version");
        assert_eq!(upgraded, SCHEMA_VERSION);
        assert!(column_exists(&conn, "tags", "parent_id").expect("parent_id exists"));

        // Existing rows and group_id links are preserved with NULL parent_id.
        let (group_id, parent_id): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT group_id, parent_id FROM tags WHERE id = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("read preserved tag");
        assert_eq!(group_id, Some(1));
        assert_eq!(parent_id, None);

        // Parent link works and replaying migration 0026 over an upgraded DB is a clean no-op.
        conn.execute("UPDATE tags SET parent_id = 1 WHERE id = 2", [])
            .expect("set parent");
        apply_0026_tag_hierarchy(&conn).expect("replay v26 idempotent");
        let parent_after_replay: Option<i64> = conn
            .query_row("SELECT parent_id FROM tags WHERE id = 2", [], |r| r.get(0))
            .expect("parent after replay");
        assert_eq!(parent_after_replay, Some(1));

        // Replaying via user_version rewind is also harmless.
        conn.execute_batch("PRAGMA user_version = 25;")
            .expect("rewind version");
        run_migrations(&mut conn).expect("replay via run_migrations");
        let parent_after_full_replay: Option<i64> = conn
            .query_row("SELECT parent_id FROM tags WHERE id = 2", [], |r| r.get(0))
            .expect("parent after full replay");
        assert_eq!(parent_after_full_replay, Some(1));

        // ON DELETE SET NULL clears parent_id when a parent row is deleted directly in SQL.
        conn.execute("DELETE FROM tags WHERE id = 1", [])
            .expect("delete parent");
        let orphaned_parent: Option<i64> = conn
            .query_row("SELECT parent_id FROM tags WHERE id = 2", [], |r| r.get(0))
            .expect("parent cleared by FK");
        assert_eq!(orphaned_parent, None);

        // Index exists and is used for parent_id lookups.
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id FROM tags WHERE parent_id = 1",
                [],
                |r| r.get(3),
            )
            .expect("explain parent lookup");
        assert!(
            plan.contains("idx_tags_parent"),
            "expected idx_tags_parent in query plan, got: {plan}"
        );
    }
}
