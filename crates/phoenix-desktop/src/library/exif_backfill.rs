//! Persistent SQLite camera EXIF indexing, non-blocking background backfill, and predicate-first
//! EXIF query evaluation (`item_exif`, schema v22).
//!
//! New imports and daemon uploads populate `item_exif` on ingest; this module backfills any
//! existing active, unlocked, EXIF-capable images in bounded background batches using a private
//! decode pool so restarts never re-scan disk headers and single-image edits never invalidate the
//! library's EXIF index.
//!
//! Locked-folder privacy: background backfill excludes every password-protected folder and its
//! descendants unless the user has unlocked it this session, and query-time resolution narrows candidates by
//! folder, tag, search, media kind, non-trashed, and `excluded_folders` BEFORE touching
//! `item_exif` or lazily probing any unindexed files on disk.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, UNIX_EPOCH};

use phoenix_core::{FolderId, ItemId, Result};
use phoenix_db::exif::{EXIF_CAPABLE_EXTS_SQL, EXIF_STALE_SQL, ExifSqlFilter, ItemExifRow};
use phoenix_media::exif_meta::CameraExif;
use rayon::prelude::*;
use rusqlite::types::Value;

use super::{
    LiveLibrary, LiveQuery, PALETTE_BACKFILL_MAX_RETRIES, PALETTE_BACKFILL_RETRY_BASE,
    PALETTE_BACKFILL_RETRY_MAX, QueryCancel, is_transient_sqlite_error, now_ms, open_read_only,
    storage_err, storage_error,
};
use crate::fast_catalog::ExifCandidates;
use crate::filters::{EffectiveExif, ExifFilter, ExifHits};

/// Active EXIF-capable images probed per background backfill transaction.
pub(crate) const EXIF_BACKFILL_BATCH: usize = 64;
/// Minimum pause between background backfill batches so interactive queries and writes stay crisp.
const EXIF_BACKFILL_PAUSE: Duration = Duration::from_millis(50);
/// Run a passive WAL checkpoint from a dedicated connection after this many EXIF backfill writes
/// so `suzaku.db-wal` stays bounded while `wal_autocheckpoint = 0` avoids writer-lock stalls.
const EXIF_BACKFILL_CHECKPOINT_EVERY: usize = 8;
/// Above this many narrowed pre-EXIF candidates, evaluate `item_exif` directly via its partial
/// SQLite indexes instead of passing a candidate ID list.
pub(crate) const EXIF_NARROW_CANDIDATE_CAP: usize = 2_000;
/// Maximum unindexed items probed lazily on a query path before deferring the rest to background
/// backfill, guaranteeing first-page loads never stall on huge or network-hosted libraries.
pub(crate) const LAZY_EXIF_PROBE_CAP: usize = 128;
/// Maximum wall-clock budget spent on a lazy query-time probe of unindexed files.
pub(crate) const LAZY_EXIF_PROBE_BUDGET: Duration = Duration::from_millis(150);

/// How long an item that could not be read is left alone before it is tried again.
const EXIF_RETRY_AFTER: Duration = Duration::from_secs(60);

/// What one EXIF backfill step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExifStep {
    /// Active unlocked candidate rows considered in this batch.
    pub(crate) scanned: usize,
    /// Rows probed on disk this step (not skipped as already-failed this session).
    pub(crate) probed: usize,
    /// Rows persisted to `item_exif` (both positive EXIF and negative probe markers).
    pub(crate) indexed: usize,
    /// Rows that contained actual camera EXIF metadata (`has_exif = 1`).
    pub(crate) with_exif: usize,
    /// Last item id scanned (cursor for the next step).
    pub(crate) last_id: i64,
}

/// Private worker pool for parallel EXIF header reads so background and lazy probing never block
/// the UI thread or contend with the global rayon catalog pool or foreground thumbnail decoders.
fn exif_decode_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .thread_name(|i| format!("suzaku-exif-{i}"))
            .build()
            .expect("exif decode pool")
    })
}

/// Converts a desktop [`ExifFilter`] into the canonical [`ExifSqlFilter`] used by `phoenix-db`.
pub(crate) fn exif_sql_filter(filter: &ExifFilter) -> ExifSqlFilter<'_> {
    ExifSqlFilter {
        camera_text: &filter.camera_text,
        lens_text: &filter.lens_text,
        iso_min: filter.iso.min,
        iso_max: filter.iso.max,
        aperture_min: filter.aperture.min,
        aperture_max: filter.aperture.max,
        focal_length_min: filter.focal_length_mm.min,
        focal_length_max: filter.focal_length_mm.max,
        exposure_min: filter.exposure_secs.min,
        exposure_max: filter.exposure_secs.max,
        has_gps: filter.has_gps,
        gps_bbox: filter.gps_bbox,
    }
}

/// Reads `(mtime_ns, file_size)` for a regular file on disk (`None` if missing or not a file).
pub(crate) fn file_mtime_and_size(path: &Path) -> Option<(i64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    Some((mtime_ns, meta.len()))
}

/// Converts an optional [`CameraExif`] extraction into a persistable [`ItemExifRow`].
pub(crate) fn exif_row_from_camera_exif(
    item_id: ItemId,
    file_mtime_ns: i64,
    file_size: u64,
    exif: Option<CameraExif>,
    indexed_at_ms: i64,
) -> ItemExifRow {
    match exif {
        Some(meta) if !meta.is_empty() => {
            let camera_label = meta.camera_label();
            let exposure_label = meta.exposure_display();
            ItemExifRow {
                item_id,
                file_mtime_ns,
                file_size,
                has_exif: true,
                camera_make: meta.make,
                camera_model: meta.model,
                camera_label,
                lens_model: meta.lens_model,
                iso: meta.iso,
                aperture: meta.aperture,
                focal_length_mm: meta.focal_length_mm,
                focal_length_35mm: meta.focal_length_35mm,
                exposure_secs: meta.exposure_secs,
                exposure_label,
                taken_at: meta.taken_at,
                gps_lat: meta.gps_latitude,
                gps_lon: meta.gps_longitude,
                gps_alt_m: meta.gps_altitude_m,
                gps_probed: true,
                indexed_at_ms,
            }
        }
        _ => ItemExifRow::empty_probe(item_id, file_mtime_ns, file_size, indexed_at_ms),
    }
}

/// Reads camera EXIF metadata from `path` on disk and packages it as an [`ItemExifRow`].
/// Returns `None` if `path` is missing, not a regular file or unreadable, so that a share that is
/// briefly offline is never recorded as "no EXIF".
pub(crate) fn probe_exif_row_for_path(
    item_id: ItemId,
    path: &Path,
    indexed_at_ms: i64,
) -> Option<ItemExifRow> {
    let (file_mtime_ns, file_size) = file_mtime_and_size(path)?;
    if !phoenix_media::exif_meta::is_readable(path) {
        return None;
    }
    let parsed = crate::assets::read_camera_exif(path);
    Some(exif_row_from_camera_exif(
        item_id,
        file_mtime_ns,
        file_size,
        parsed,
        indexed_at_ms,
    ))
}

fn recently_failed(failed: &HashMap<i64, Instant>, id: i64) -> bool {
    failed
        .get(&id)
        .is_some_and(|at| at.elapsed() < EXIF_RETRY_AFTER)
}

fn row_matches_filter(row: &ItemExifRow, filter: &ExifFilter) -> bool {
    let meta = if row.has_exif {
        CameraExif {
            make: row.camera_make.clone(),
            model: row.camera_model.clone(),
            lens_model: row.lens_model.clone(),
            iso: row.iso,
            aperture: row.aperture,
            exposure_secs: row.exposure_secs,
            exposure_label: row.exposure_label.clone(),
            focal_length_mm: row.focal_length_mm,
            focal_length_35mm: row.focal_length_35mm,
            taken_at: row.taken_at.clone(),
            gps_latitude: row.gps_lat,
            gps_longitude: row.gps_lon,
            gps_altitude_m: row.gps_alt_m,
        }
    } else {
        CameraExif::default()
    };
    filter.matches(&meta)
}

pub(crate) fn locked_folders_clause(
    locked: &HashSet<FolderId>,
    binds: &mut Vec<Value>,
) -> Option<String> {
    if locked.is_empty() {
        return None;
    }
    let mut sorted: Vec<u32> = locked.iter().map(|f| f.0).collect();
    sorted.sort_unstable();
    if sorted.len() <= 64 {
        let placeholders: Vec<String> = sorted
            .into_iter()
            .map(|id| {
                binds.push(Value::Integer(i64::from(id)));
                format!("?{}", binds.len())
            })
            .collect();
        Some(format!(
            "NOT EXISTS (SELECT 1 FROM item_folders lf \
             WHERE lf.item_id = i.id AND lf.folder_id IN ({}))",
            placeholders.join(", ")
        ))
    } else {
        let mut json_arr = String::with_capacity(sorted.len() * 6 + 2);
        json_arr.push('[');
        for (idx, id) in sorted.into_iter().enumerate() {
            if idx > 0 {
                json_arr.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(json_arr, "{id}");
        }
        json_arr.push(']');
        binds.push(Value::Text(json_arr));
        let param = binds.len();
        Some(format!(
            "NOT EXISTS (SELECT 1 FROM item_folders lf \
             WHERE lf.item_id = i.id \
               AND lf.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?{param})))"
        ))
    }
}

impl LiveLibrary {
    /// Shares session unlocks with EXIF, OCR, and funscript background workers. Returns true on a new unlock.
    pub(crate) fn set_exif_unlocked_folders(&self, unlocked: &HashSet<FolderId>) -> bool {
        let mut current = self
            .exif_unlocked_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let opened = !unlocked.is_subset(&current);
        let changed = *current != *unlocked;
        if changed {
            current.clone_from(unlocked);
        }
        drop(current);
        if changed {
            crate::funscript::automatch::on_lock_state_changed();
        }
        opened
    }

    /// Authoritative locked folder IDs for background funscript workers (watched folder,
    /// auto-match, legacy absorption). Fails closed to every password-protected folder in SQLite
    /// unless explicitly unlocked via [`Self::set_exif_unlocked_folders`].
    pub(crate) fn effective_locked_folder_ids(&self) -> phoenix_core::Result<Vec<FolderId>> {
        let conn = super::open_read_only(&self.db_path)?;
        let locked = self.exif_locked_folders(&conn)?;
        let mut out: Vec<FolderId> = locked.into_iter().collect();
        out.sort_unstable_by_key(|f| f.0);
        Ok(out)
    }

    fn exif_locked_folders(&self, conn: &rusqlite::Connection) -> Result<HashSet<FolderId>> {
        let unlocked = self
            .exif_unlocked_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        phoenix_db::folders::locked_folder_ids_in_conn(conn, &unlocked)
    }

    /// How much one query may probe on disk. Normally a small slice, because the background
    /// backfill indexes the rest. Read-Only Mode has no backfill, so the query reads every
    /// candidate itself and keeps the rows in memory (`exif_read_only_rows`).
    fn exif_query_probe_limits(&self) -> (usize, Duration) {
        if self.is_read_only() {
            (usize::MAX, Duration::MAX)
        } else {
            (LAZY_EXIF_PROBE_CAP, LAZY_EXIF_PROBE_BUDGET)
        }
    }

    /// One non-blocking background EXIF backfill step: probes up to `batch` active, unlocked,
    /// EXIF-capable images with `id > after` that have no fresh row in `item_exif` yet, and
    /// persists both positive and negative results in one bookkeeping commit.
    ///
    /// Opens a dedicated read-only connection so foreground UI/detail reads on `self.aux()` are
    /// never blocked behind a `LEFT JOIN item_exif` scan.
    #[cfg(test)]
    pub(crate) fn backfill_exif_step(&self, after: i64, batch: usize) -> Result<Option<ExifStep>> {
        if self.is_read_only() {
            return Ok(None);
        }
        let read_conn = open_read_only(&self.db_path)?;
        self.backfill_exif_step_on(&read_conn, after, batch, false)
    }

    fn backfill_exif_step_on(
        &self,
        conn: &rusqlite::Connection,
        after: i64,
        batch: usize,
        wait_catalog_before_commit: bool,
    ) -> Result<Option<ExifStep>> {
        if self.is_read_only() {
            return Ok(None);
        }
        let candidates: Vec<(i64, String, String, String)> = {
            let locked = self.exif_locked_folders(conn)?;
            let mut binds = vec![Value::Integer(after), Value::Integer(batch as i64)];
            let locked_sql = locked_folders_clause(&locked, &mut binds)
                .map(|c| format!(" AND {c}"))
                .unwrap_or_default();
            let sql = format!(
                "SELECT i.id, i.eagle_id, i.name, i.ext
                 FROM items i
                 LEFT JOIN item_exif ie ON ie.item_id = i.id
                 WHERE i.id > ?1
                   AND i.trashed_at_ms IS NULL
                   AND i.kind = 'image'
                   AND LOWER(i.ext) IN {EXIF_CAPABLE_EXTS_SQL}
                   AND {EXIF_STALE_SQL}
                   {locked_sql}
                 ORDER BY i.id
                 LIMIT ?2"
            );
            let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
            stmt.query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(storage_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(storage_err)?
        };

        let Some(last_id) = candidates.last().map(|c| c.0) else {
            return Ok(None);
        };

        let todo: Vec<&(i64, String, String, String)> = {
            let failed = self.exif_failed.lock().unwrap_or_else(|e| e.into_inner());
            candidates
                .iter()
                .filter(|c| !recently_failed(&failed, c.0))
                .collect()
        };

        let stamped_at = now_ms();
        let results: Vec<(i64, Option<ItemExifRow>)> = exif_decode_pool().install(|| {
            todo.par_iter()
                .map(|(id, eagle_id, name, ext)| {
                    let row = u32::try_from(*id).ok().and_then(|uid| {
                        let path = self.resolve_original_asset_only_on_disk(eagle_id, name, ext)?;
                        probe_exif_row_for_path(ItemId(uid), &path, stamped_at)
                    });
                    (*id, row)
                })
                .collect()
        });

        let mut rows = Vec::with_capacity(results.len());
        let mut with_exif = 0usize;
        {
            let mut failed = self.exif_failed.lock().unwrap_or_else(|e| e.into_inner());
            for (id, row) in results {
                match row {
                    Some(r) => {
                        if r.has_exif {
                            with_exif += 1;
                        }
                        rows.push(r);
                    }
                    None => {
                        failed.insert(id, Instant::now());
                    }
                }
            }
        }

        let indexed = if rows.is_empty() {
            0
        } else {
            if wait_catalog_before_commit {
                self.wait_while_catalog_builds();
            }
            self.write_exif_rows(&rows)?
        };

        Ok(Some(ExifStep {
            scanned: candidates.len(),
            probed: todo.len(),
            indexed,
            with_exif,
            last_id,
        }))
    }

    /// Writes `rows` into `item_exif` as a single bookkeeping commit so the warm `FastCatalog`
    /// stays valid (no catalog-indexed column changes). Uses backfill WAL pragmas so commits
    /// never stall holding the writer mutex, and atomically restamps `FastCatalog` inside the
    /// `bookkeeping_in_flight` guard so UI queries never mistake this commit for a foreign one.
    /// Skips all writes in Read-Only Mode.
    pub(crate) fn write_exif_rows(&self, rows: &[ItemExifRow]) -> Result<usize> {
        if rows.is_empty() || self.is_read_only() {
            return Ok(0);
        }
        let mut db = self.lock_writer_ready()?;
        // Read-Only Mode may have been turned on while this waited for the writer.
        if self.is_read_only() {
            return Ok(0);
        }
        let written: usize = Self::with_backfill_pragmas(&mut db, |db| -> Result<usize> {
            let (written, _) = self.run_bookkeeping_tx(db, |tx| {
                let written = phoenix_db::exif::upsert_item_exif_batch(tx, rows)?;
                Ok((written > 0, written))
            })?;
            Ok(written)
        })?;
        if written > 0
            && let Ok(guard) = self.catalog.read()
            && let Some((_, cat)) = guard.as_ref()
        {
            cat.invalidate_recent_queries();
        }
        Ok(written)
    }

    /// Starts the non-blocking background EXIF backfill thread (at most one per library).
    pub fn spawn_exif_backfill(lib: &Arc<Self>) {
        Self::spawn_exif_backfill_notifying(lib, || {});
    }

    /// Same as [`Self::spawn_exif_backfill`], invoking `on_done` when the run finishes after
    /// indexing at least one item with camera EXIF metadata so an open EXIF view can refresh.
    /// If a backfill pass is already in flight, registers `on_done` so it still runs when that
    /// pass finishes. No-op while Read-Only Mode is active.
    pub fn spawn_exif_backfill_notifying(lib: &Arc<Self>, on_done: impl FnOnce() + Send + 'static) {
        if lib.is_read_only() {
            return;
        }
        let start_new = {
            let mut waiters = lib
                .exif_backfill_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            waiters.push(Box::new(on_done));
            // A pass that is already past newly unlocked or imported items must look again.
            lib.exif_backfill_again.store(true, Ordering::Release);
            lib.exif_backfill_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        };
        if !start_new {
            return;
        }
        let weak = Arc::downgrade(lib);
        let spawned = std::thread::Builder::new()
            .name("suzaku-exif-backfill".into())
            .spawn(move || {
                let mut with_exif = 0;
                let waiters: Vec<Box<dyn FnOnce() + Send + 'static>> = loop {
                    if let Some(lib) = weak.upgrade() {
                        lib.exif_backfill_again.store(false, Ordering::Release);
                    }
                    with_exif += Self::run_exif_backfill(&weak, true);
                    let Some(lib) = weak.upgrade() else {
                        break Vec::new();
                    };
                    let mut guard = lib
                        .exif_backfill_waiters
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if lib.exif_backfill_again.load(Ordering::Acquire) && !lib.is_read_only() {
                        continue;
                    }
                    lib.exif_backfill_running.store(false, Ordering::Release);
                    break std::mem::take(&mut *guard);
                };
                if with_exif > 0 {
                    for cb in waiters {
                        cb();
                    }
                }
            });
        if spawned.is_err() {
            let mut guard = lib
                .exif_backfill_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.clear();
            lib.exif_backfill_running.store(false, Ordering::Release);
        }
    }

    pub(crate) fn run_exif_backfill(lib: &Weak<Self>, idle: bool) -> usize {
        let Some(first_lib) = lib.upgrade() else {
            return 0;
        };
        if first_lib.is_read_only() {
            return 0;
        }
        let Ok(read_conn) = open_read_only(&first_lib.db_path) else {
            return 0;
        };
        let checkpointer = rusqlite::Connection::open(&first_lib.db_path)
            .ok()
            .inspect(|conn| {
                let _ = conn.busy_timeout(Duration::from_millis(250));
            });
        drop(first_lib);

        let mut after = 0i64;
        let mut failures = 0u32;
        let mut batches_written = 0usize;
        let mut total_with_exif = 0usize;
        loop {
            let Some(lib) = lib.upgrade() else {
                return total_with_exif;
            };
            if lib.is_read_only() {
                return total_with_exif;
            }
            lib.wait_while_catalog_builds();
            if idle && crate::assets::is_thumbnail_decode_busy() {
                drop(lib);
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            let started = Instant::now();
            match lib.backfill_exif_step_on(&read_conn, after, EXIF_BACKFILL_BATCH, idle) {
                Ok(Some(step)) => {
                    failures = 0;
                    after = step.last_id;
                    total_with_exif += step.with_exif;
                    if step.indexed > 0 {
                        batches_written += 1;
                        if batches_written.is_multiple_of(EXIF_BACKFILL_CHECKPOINT_EVERY)
                            && let Some(conn) = &checkpointer
                        {
                            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
                        }
                    }
                }
                Ok(None) => {
                    if batches_written > 0
                        && let Some(conn) = &checkpointer
                    {
                        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
                    }
                    return total_with_exif;
                }
                Err(e)
                    if is_transient_sqlite_error(&e) && failures < PALETTE_BACKFILL_MAX_RETRIES =>
                {
                    failures += 1;
                    drop(lib);
                    let wait = PALETTE_BACKFILL_RETRY_BASE * 2u32.saturating_pow(failures.min(7));
                    std::thread::sleep(wait.min(PALETTE_BACKFILL_RETRY_MAX));
                    continue;
                }
                Err(error) => {
                    eprintln!("suzaku: EXIF backfill stopped: {error}");
                    return total_with_exif;
                }
            }
            drop(lib);
            if idle {
                std::thread::sleep((started.elapsed() * 2).max(EXIF_BACKFILL_PAUSE));
            }
        }
    }

    /// Probes up to `cap` unindexed candidate IDs (within `budget` wall-clock time) in parallel
    /// and persists their `ItemExifRow`s to SQLite as a best-effort bookkeeping commit.
    pub(crate) fn probe_and_persist_exif_ids(
        &self,
        ids: &[u32],
        cap: usize,
        budget: Duration,
        cancel: Option<&QueryCancel>,
    ) -> Result<Vec<ItemExifRow>> {
        if ids.is_empty() || cap == 0 {
            return Ok(Vec::new());
        }
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        let started = Instant::now();
        let read_only = self.is_read_only();
        let mut probed_rows = Vec::new();
        if read_only {
            let known = self
                .exif_read_only_rows
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            probed_rows.extend(ids.iter().filter_map(|id| known.get(id).cloned()));
        }
        let known: HashSet<u32> = probed_rows.iter().map(|row| row.item_id.0).collect();

        let todo_ids: Vec<u32> = {
            let failed = self.exif_failed.lock().unwrap_or_else(|e| e.into_inner());
            ids.iter()
                .copied()
                .filter(|id| !known.contains(id) && !recently_failed(&failed, i64::from(*id)))
                .take(cap)
                .collect()
        };
        if todo_ids.is_empty() {
            return Ok(probed_rows);
        }

        // Fetch path hints for just the bounded slice of unindexed narrowed candidates.
        let mut metadata_rows: Vec<(u32, String, String, String)> =
            Vec::with_capacity(todo_ids.len());
        {
            let db = self.aux();
            let conn = db.conn();
            for chunk in todo_ids.chunks(256) {
                if superseded() {
                    return Err(storage_error("query superseded".to_string()));
                }
                let marks = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT id, eagle_id, name, ext FROM items
                     WHERE id IN ({marks}) AND trashed_at_ms IS NULL AND kind = 'image'
                       AND LOWER(ext) IN {EXIF_CAPABLE_EXTS_SQL}"
                );
                let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                        Ok((
                            r.get::<_, u32>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    })
                    .map_err(storage_err)?;
                metadata_rows.extend(rows.flatten());
            }
        }
        if metadata_rows.is_empty() {
            return Ok(probed_rows);
        }

        // Probe in small parallel chunks so we honor cancellation and the wall-clock budget.
        let stamped_at = now_ms();
        for chunk in metadata_rows.chunks(16) {
            if superseded() {
                return Err(storage_error("query superseded".to_string()));
            }
            if !probed_rows.is_empty() && started.elapsed() >= budget {
                break;
            }
            let chunk_results: Vec<(u32, Option<ItemExifRow>)> = exif_decode_pool().install(|| {
                chunk
                    .par_iter()
                    .map(|(id, eagle_id, name, ext)| {
                        let row = self
                            .resolve_original_asset_only_on_disk(eagle_id, name, ext)
                            .and_then(|path| {
                                probe_exif_row_for_path(ItemId(*id), &path, stamped_at)
                            });
                        (*id, row)
                    })
                    .collect()
            });
            let mut failed = self.exif_failed.lock().unwrap_or_else(|e| e.into_inner());
            for (id, row) in chunk_results {
                match row {
                    Some(r) => {
                        if read_only {
                            self.exif_read_only_rows
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(id, r.clone());
                        }
                        probed_rows.push(r);
                    }
                    None => {
                        failed.insert(i64::from(id), Instant::now());
                    }
                }
            }
        }

        // Best-effort persistence: never write SQLite in Read-Only Mode, and never fail a read
        // query if another process holds a write lock.
        if !probed_rows.is_empty() && !self.is_read_only() {
            let _ = self.write_exif_rows(&probed_rows);
        }

        Ok(probed_rows)
    }

    /// Checks a single item's persisted `item_exif` row against `(file_mtime_ns, file_size)` on
    /// disk; if missing or stale, re-probes the file and updates `item_exif` (unless read-only).
    pub(crate) fn refresh_item_exif_if_stale(
        &self,
        item_id: ItemId,
        path: &Path,
    ) -> Option<CameraExif> {
        let (mtime_ns, file_size) = file_mtime_and_size(path)?;
        let cached = {
            let db = self.aux();
            phoenix_db::exif::get_item_exif(db.conn(), item_id)
                .ok()
                .flatten()
        };
        if let Some(row) = cached
            && row.file_mtime_ns == mtime_ns
            && row.file_size == file_size
            && row.gps_probed
        {
            return row.has_exif.then_some(CameraExif {
                make: row.camera_make,
                model: row.camera_model,
                lens_model: row.lens_model,
                iso: row.iso,
                aperture: row.aperture,
                exposure_secs: row.exposure_secs,
                exposure_label: row.exposure_label,
                focal_length_mm: row.focal_length_mm,
                focal_length_35mm: row.focal_length_35mm,
                taken_at: row.taken_at,
                gps_latitude: row.gps_lat,
                gps_longitude: row.gps_lon,
                gps_altitude_m: row.gps_alt_m,
            });
        }
        let fresh_row = probe_exif_row_for_path(item_id, path, now_ms())?;
        if !self.is_read_only() {
            let _ = self.write_exif_rows(std::slice::from_ref(&fresh_row));
        }
        fresh_row.has_exif.then_some(CameraExif {
            make: fresh_row.camera_make,
            model: fresh_row.camera_model,
            lens_model: fresh_row.lens_model,
            iso: fresh_row.iso,
            aperture: fresh_row.aperture,
            exposure_secs: fresh_row.exposure_secs,
            exposure_label: fresh_row.exposure_label,
            focal_length_mm: fresh_row.focal_length_mm,
            focal_length_35mm: fresh_row.focal_length_35mm,
            taken_at: fresh_row.taken_at,
            gps_latitude: fresh_row.gps_lat,
            gps_longitude: fresh_row.gps_lon,
            gps_altitude_m: fresh_row.gps_alt_m,
        })
    }

    /// Resolves EXIF/GPS filter hits for `query` using the warm [`FastCatalog`] to apply narrower
    /// folder, tag, search, media-kind, non-trashed, and locked-folder predicates FIRST before
    /// consulting SQLite `item_exif` (or probing any bounded unindexed remainder).
    pub(crate) fn resolve_exif_hits_for_catalog(
        &self,
        query: &LiveQuery,
        fts_ids: Option<&[u32]>,
        cancel: Option<&QueryCancel>,
    ) -> Result<Option<ExifHits>> {
        let effective = crate::filters::effective_exif_filter(&query.extra, &query.search);
        let filter = match effective {
            EffectiveExif::None => return Ok(None),
            EffectiveExif::Contradictory => {
                return Ok(Some(ExifHits::Include(Arc::new(Vec::new()))));
            }
            EffectiveExif::Active(f) => f,
        };
        // Read-Only Mode probes the candidates itself, so it needs exactly this query's ones.
        let narrow_cap = if self.is_read_only() {
            usize::MAX
        } else {
            EXIF_NARROW_CANDIDATE_CAP
        };
        let Some(candidates) = self.with_fresh_catalog(|cat| {
            cat.matched_exif_candidates_capped(query, fts_ids, narrow_cap)
        }) else {
            return Ok(None);
        };
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        if filter.is_negated_gps_only() {
            let pos_gps = ExifSqlFilter {
                has_gps: Some(true),
                ..ExifSqlFilter::default()
            };
            return match candidates {
                ExifCandidates::Empty => Ok(Some(ExifHits::Exclude(Arc::new(Vec::new())))),
                ExifCandidates::Narrow(candidate_ids) => {
                    let (mut geotagged, unindexed) = self.run_interruptible(|conn| {
                        if superseded() {
                            return Err(storage_error("query superseded".to_string()));
                        }
                        phoenix_db::exif::query_matching_within_candidates(
                            conn,
                            &pos_gps,
                            &candidate_ids,
                        )
                    })?;
                    if !unindexed.is_empty() {
                        let (cap, budget) = self.exif_query_probe_limits();
                        let probed =
                            self.probe_and_persist_exif_ids(&unindexed, cap, budget, cancel)?;
                        if !probed.is_empty() {
                            let probed_ids: HashSet<u32> =
                                probed.iter().map(|r| r.item_id.0).collect();
                            geotagged.retain(|id| !probed_ids.contains(id));
                            for row in &probed {
                                if row.valid_gps_coords().is_some() {
                                    geotagged.push(row.item_id.0);
                                }
                            }
                            geotagged.sort_unstable();
                            geotagged.dedup();
                        }
                    }
                    Ok(Some(ExifHits::Exclude(Arc::new(geotagged))))
                }
                ExifCandidates::Wide(_) => {
                    let mut geotagged = self.run_interruptible(|conn| {
                        if superseded() {
                            return Err(storage_error("query superseded".to_string()));
                        }
                        phoenix_db::exif::query_matching_item_ids(conn, &pos_gps)
                    })?;
                    if geotagged.is_empty() {
                        let sample_unindexed = self.find_unindexed_unlocked_sample(
                            &query.extra.excluded_folders,
                            LAZY_EXIF_PROBE_CAP,
                            cancel,
                        )?;
                        if !sample_unindexed.is_empty() {
                            let probed = self.probe_and_persist_exif_ids(
                                &sample_unindexed,
                                LAZY_EXIF_PROBE_CAP,
                                LAZY_EXIF_PROBE_BUDGET,
                                cancel,
                            )?;
                            for row in &probed {
                                if row.valid_gps_coords().is_some() {
                                    geotagged.push(row.item_id.0);
                                }
                            }
                            geotagged.sort_unstable();
                            geotagged.dedup();
                        }
                    }
                    Ok(Some(ExifHits::Exclude(Arc::new(geotagged))))
                }
            };
        }
        let sql_filter = exif_sql_filter(&filter);
        match candidates {
            ExifCandidates::Empty => Ok(Some(ExifHits::Include(Arc::new(Vec::new())))),
            ExifCandidates::Narrow(candidate_ids) => {
                let (mut matched, unindexed) = self.run_interruptible(|conn| {
                    if superseded() {
                        return Err(storage_error("query superseded".to_string()));
                    }
                    phoenix_db::exif::query_matching_within_candidates(
                        conn,
                        &sql_filter,
                        &candidate_ids,
                    )
                })?;
                if !unindexed.is_empty() {
                    let (cap, budget) = self.exif_query_probe_limits();
                    let probed =
                        self.probe_and_persist_exif_ids(&unindexed, cap, budget, cancel)?;
                    if !probed.is_empty() {
                        let probed_ids: HashSet<u32> = probed.iter().map(|r| r.item_id.0).collect();
                        // Replace any stale cached match verdict for items we successfully re-probed.
                        matched.retain(|id| !probed_ids.contains(id));
                        for row in &probed {
                            if row_matches_filter(row, &filter) {
                                matched.push(row.item_id.0);
                            }
                        }
                        matched.sort_unstable();
                        matched.dedup();
                    }
                }
                Ok(Some(ExifHits::Include(Arc::new(matched))))
            }
            ExifCandidates::Wide(_) => {
                let mut matched = self.run_interruptible(|conn| {
                    if superseded() {
                        return Err(storage_error("query superseded".to_string()));
                    }
                    phoenix_db::exif::query_matching_item_ids(conn, &sql_filter)
                })?;
                // On a freshly upgraded v22/v25 DB before background backfill has populated
                // `item_exif`, probe a small bounded slice of active unlocked unindexed images so
                // initial hits can appear without ever stalling the first 64 grid tiles.
                if matched.is_empty() {
                    let sample_unindexed = self.find_unindexed_unlocked_sample(
                        &query.extra.excluded_folders,
                        LAZY_EXIF_PROBE_CAP,
                        cancel,
                    )?;
                    if !sample_unindexed.is_empty() {
                        let probed = self.probe_and_persist_exif_ids(
                            &sample_unindexed,
                            LAZY_EXIF_PROBE_CAP,
                            LAZY_EXIF_PROBE_BUDGET,
                            cancel,
                        )?;
                        for row in &probed {
                            if row_matches_filter(row, &filter) {
                                matched.push(row.item_id.0);
                            }
                        }
                        matched.sort_unstable();
                        matched.dedup();
                    }
                }
                Ok(Some(ExifHits::Include(Arc::new(matched))))
            }
        }
    }

    fn find_unindexed_unlocked_sample(
        &self,
        excluded_folders: &[FolderId],
        limit: usize,
        cancel: Option<&QueryCancel>,
    ) -> Result<Vec<u32>> {
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        self.run_interruptible(|conn| {
            if superseded() {
                return Err(storage_error("query superseded".to_string()));
            }
            let mut locked = self.exif_locked_folders(conn)?;
            locked.extend(excluded_folders.iter().copied());
            let mut binds = vec![Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX))];
            let locked_sql = locked_folders_clause(&locked, &mut binds)
                .map(|c| format!(" AND {c}"))
                .unwrap_or_default();
            let sql = format!(
                "SELECT i.id
                 FROM items i
                 LEFT JOIN item_exif ie ON ie.item_id = i.id
                 WHERE i.trashed_at_ms IS NULL
                   AND i.kind = 'image'
                   AND LOWER(i.ext) IN {EXIF_CAPABLE_EXTS_SQL}
                   AND {EXIF_STALE_SQL}
                   {locked_sql}
                 ORDER BY i.created_at_ms DESC, i.id DESC
                 LIMIT ?1"
            );
            let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                    r.get::<_, u32>(0)
                })
                .map_err(storage_err)?;
            let mut out = Vec::new();
            for row in rows {
                if superseded() {
                    return Err(storage_error("query superseded".to_string()));
                }
                if let Ok(id) = row {
                    out.push(id);
                }
            }
            Ok(out)
        })
    }

    /// Cold-catalog / SQL-fallback helper: finds up to [`LAZY_EXIF_PROBE_CAP`] unindexed
    /// EXIF-capable images that ALREADY pass all non-EXIF predicates of `query` (folder, tag,
    /// search, locked folders, non-trashed), then probes & persists them into `item_exif` before
    /// the main SQLite query runs against `item_exif`.
    ///
    /// In Read-Only Mode nothing can be persisted: every such image is probed in memory, and the
    /// returned query carries the matches in `hits.exif` for the SQL to add.
    pub(crate) fn ensure_narrow_sql_exif_indexed(
        &self,
        query: &LiveQuery,
        cancel: Option<&QueryCancel>,
    ) -> Result<Option<LiveQuery>> {
        let EffectiveExif::Active(filter) =
            crate::filters::effective_exif_filter(&query.extra, &query.search)
        else {
            return Ok(None);
        };
        let (cap, budget) = self.exif_query_probe_limits();
        let superseded = || cancel.is_some_and(QueryCancel::cancelled);
        let built = Self::build_query_without_exif(query);

        let extra_cond = format!(
            "i.kind = 'image' AND LOWER(i.ext) IN {EXIF_CAPABLE_EXTS_SQL} \
             AND {EXIF_STALE_SQL}"
        );
        let where_sql = if built.where_sql.is_empty() {
            format!("WHERE {extra_cond}")
        } else {
            format!("{} AND {extra_cond}", built.where_sql)
        };
        let mut binds = built.binds;
        binds.push(Value::Integer(i64::try_from(cap).unwrap_or(i64::MAX)));
        let limit_idx = binds.len();
        let sql = format!(
            "{}SELECT i.id
             FROM items i
             LEFT JOIN item_exif ie ON ie.item_id = i.id
             {}
             {}
             {}
             LIMIT ?{limit_idx}",
            built.cte_sql, built.join_sql, where_sql, built.order_sql
        );
        let unindexed: Vec<u32> = self.run_interruptible(|conn| {
            if superseded() {
                return Err(storage_error("query superseded".to_string()));
            }
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| storage_error(format!("prepare narrow sql exif probe: {e}")))?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                    r.get::<_, u32>(0)
                })
                .map_err(|e| storage_error(format!("query narrow sql exif probe: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                if superseded() {
                    return Err(storage_error("query superseded".to_string()));
                }
                if let Ok(id) = row {
                    out.push(id);
                }
            }
            Ok(out)
        })?;
        if unindexed.is_empty() {
            return Ok(None);
        }
        let probed = self.probe_and_persist_exif_ids(&unindexed, cap, budget, cancel)?;
        if !self.is_read_only() {
            return Ok(None);
        }
        let mut next = query.clone();
        next.extra.hits.exif = Some(if filter.is_negated_gps_only() {
            ExifHits::Exclude(Arc::new(
                probed
                    .iter()
                    .filter(|row| row.valid_gps_coords().is_some())
                    .map(|row| row.item_id.0)
                    .collect(),
            ))
        } else {
            ExifHits::Include(Arc::new(
                probed
                    .iter()
                    .filter(|row| row_matches_filter(row, &filter))
                    .map(|row| row.item_id.0)
                    .collect(),
            ))
        });
        Ok(Some(next))
    }

    /// Reads the `item_exif` row for `item_id` if present (used by tests and diagnostics).
    #[cfg(test)]
    pub(crate) fn item_exif_for_test(&self, item_id: ItemId) -> Option<ItemExifRow> {
        let db = self.aux();
        phoenix_db::exif::get_item_exif(db.conn(), item_id)
            .ok()
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{ExtraQuery, Span};
    use crate::library::tests::seeded_library;
    use image::{ExtendedColorType, ImageEncoder};
    use phoenix_core::Filter;

    /// Builds a valid JPEG containing Sony/Canon EXIF metadata for deterministic desktop tests.
    fn jpeg_with_camera_exif(make: &[u8], model: &[u8], lens: &[u8], iso: u32) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());

        let ifd0_count: u16 = 3;
        let exif_ifd_off: u32 = 50;
        let exif_ifd_count: u16 = 5;
        let mut data_off: u32 = 116;
        let mut data_blob = Vec::new();

        let push_ascii = |blob: &mut Vec<u8>, off: &mut u32, s: &[u8]| -> (u32, u32) {
            let start = *off;
            blob.extend_from_slice(s);
            blob.push(0);
            let len = (s.len() + 1) as u32;
            *off += len;
            (len, start)
        };
        let push_rational = |blob: &mut Vec<u8>, off: &mut u32, num: u32, den: u32| -> u32 {
            let start = *off;
            blob.extend_from_slice(&num.to_le_bytes());
            blob.extend_from_slice(&den.to_le_bytes());
            *off += 8;
            start
        };

        let (make_len, make_off) = push_ascii(&mut data_blob, &mut data_off, make);
        let (model_len, model_off) = push_ascii(&mut data_blob, &mut data_off, model);
        let exp_off = push_rational(&mut data_blob, &mut data_off, 1, 250);
        let fnum_off = push_rational(&mut data_blob, &mut data_off, 28, 10);
        let fl_off = push_rational(&mut data_blob, &mut data_off, 50, 1);
        let (lens_len, lens_off) = push_ascii(&mut data_blob, &mut data_off, lens);

        let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&tag.to_le_bytes());
            e[2..4].copy_from_slice(&ty.to_le_bytes());
            e[4..8].copy_from_slice(&count.to_le_bytes());
            e[8..12].copy_from_slice(&val.to_le_bytes());
            e
        };

        tiff.extend_from_slice(&ifd0_count.to_le_bytes());
        tiff.extend_from_slice(&entry(0x010F, 2, make_len, make_off));
        tiff.extend_from_slice(&entry(0x0110, 2, model_len, model_off));
        tiff.extend_from_slice(&entry(0x8769, 4, 1, exif_ifd_off));
        tiff.extend_from_slice(&0u32.to_le_bytes());

        tiff.extend_from_slice(&exif_ifd_count.to_le_bytes());
        tiff.extend_from_slice(&entry(0x829A, 5, 1, exp_off));
        tiff.extend_from_slice(&entry(0x829D, 5, 1, fnum_off));
        tiff.extend_from_slice(&entry(0x8827, 3, 1, iso));
        tiff.extend_from_slice(&entry(0x920A, 5, 1, fl_off));
        tiff.extend_from_slice(&entry(0xA434, 2, lens_len, lens_off));
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&data_blob);

        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .write_image(&[120u8; 4 * 4 * 3], 4, 4, ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        let mut app1 = Vec::new();
        app1.extend_from_slice(&[0xFF, 0xE1]);
        let seg_len = (2 + 6 + tiff.len()) as u16;
        app1.extend_from_slice(&seg_len.to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn plain_jpeg() -> Vec<u8> {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .write_image(&[90u8; 4 * 4 * 3], 4, 4, ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        jpeg
    }

    #[test]
    fn sqlite_exif_backfill_persists_across_restarts_and_skips_locked_folders() {
        let (lib, dir) = seeded_library("exif-backfill-locked");
        let images = lib.library_root.clone().unwrap().join("images");

        let j1 = jpeg_with_camera_exif(b"SONY", b"ILCE-7M4", b"FE 50mm", 800);
        let j2 = plain_jpeg();
        let j3 = jpeg_with_camera_exif(b"SONY", b"ILCE-7M4", b"FE 85mm", 1600);
        // Update seeded items 1, 2, 3 to jpg with matching byte sizes and place real files on disk.
        lib.exec_sql_for_test(&format!(
            "UPDATE items SET ext = 'jpg', size_bytes = {} WHERE id = 1;
             UPDATE items SET ext = 'jpg', size_bytes = {} WHERE id = 2;
             UPDATE items SET ext = 'jpg', size_bytes = {} WHERE id = 3;",
            j1.len(),
            j2.len(),
            j3.len(),
        ));
        let p1 = images.join("EAGLE00000001.info/item1.jpg");
        let p2 = images.join("EAGLE00000002.info/item2.jpg");
        let p3 = images.join("EAGLE00000003.info/item3.jpg");
        for p in [&p1, &p2, &p3] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(&p1, &j1).unwrap();
        std::fs::write(&p2, &j2).unwrap();
        std::fs::write(&p3, &j3).unwrap();

        // Put item 3 inside a password-protected folder (folder 99).
        lib.exec_sql_for_test(
            "INSERT INTO folders (id, name, modified_at_ms, sort_order, eagle_extra_json)
             VALUES (99, 'Private Vault', 1, 1, '{\"password\":\"secret-hash\"}');
             INSERT INTO item_folders (item_id, folder_id, position) VALUES (3, 99, 0);",
        );

        // Run backfill to completion.
        let mut after = 0;
        let mut total_indexed = 0;
        while let Some(step) = lib.backfill_exif_step(after, 10).unwrap() {
            after = step.last_id;
            total_indexed += step.indexed;
        }
        assert!(total_indexed >= 2, "expected items 1 and 2 to be indexed");

        // Item 1 has positive EXIF, item 2 has negative probe marker, item 3 (locked) was skipped!
        let r1 = lib.item_exif_for_test(ItemId(1)).expect("item 1 indexed");
        assert!(r1.has_exif);
        assert_eq!(r1.camera_label.as_deref(), Some("SONY ILCE-7M4"));
        assert_eq!(r1.iso, Some(800));

        let r2 = lib
            .item_exif_for_test(ItemId(2))
            .expect("item 2 negative-cached");
        assert!(!r2.has_exif);

        assert!(
            lib.item_exif_for_test(ItemId(3)).is_none(),
            "locked folder item must never be probed by background EXIF backfill"
        );

        // Remove disk files to prove a restarted library answers EXIF queries purely from SQLite
        // with ZERO disk I/O!
        std::fs::remove_file(&p1).unwrap();
        std::fs::remove_file(&p2).unwrap();

        let reopened = LiveLibrary::open(&lib.db_path).expect("reopen library");
        let cat = crate::fast_catalog::FastCatalog::build_from_conn(reopened.aux().conn())
            .expect("build warm catalog");
        reopened.install_fresh_catalog_for_test(cat);

        let mut query = LiveQuery {
            filter: Filter::default(),
            extra: ExtraQuery {
                exif: ExifFilter {
                    camera_text: "sony".into(),
                    iso: Span {
                        min: Some(400),
                        max: Some(1200),
                    },
                    ..ExifFilter::default()
                },
                excluded_folders: vec![FolderId(99)],
                ..ExtraQuery::default()
            },
            ..LiveQuery::default()
        };
        let snap = reopened
            .query_snapshot(&query, None)
            .expect("warm catalog exif query");
        assert_eq!(snap.ids, vec![1]);

        // Even on the cold SQL path (manual folder or unbuilt catalog), item 1 matches from SQLite
        // and locked item 3 never leaks.
        query.extra.exif.iso = Span::default();
        let cold = LiveLibrary::open(&lib.db_path).expect("reopen cold");
        let page = cold
            .query_first_page(&query, 64, None)
            .expect("cold sql exif query");
        let ids: Vec<u32> = page.items.iter().map(|i| i.id.0).collect();
        assert_eq!(ids, vec![1]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn predicate_ordering_narrows_by_folder_before_probing_unindexed_exif_files() {
        let (lib, dir) = seeded_library("exif-predicate-order");
        let images = lib.library_root.clone().unwrap().join("images");
        lib.exec_sql_for_test("UPDATE items SET ext = 'jpg' WHERE id IN (1, 2);");

        let p1 = images.join("EAGLE00000001.info/item1.jpg");
        let p2 = images.join("EAGLE00000002.info/item2.jpg");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::create_dir_all(p2.parent().unwrap()).unwrap();
        std::fs::write(
            &p1,
            jpeg_with_camera_exif(b"Canon", b"Canon EOS R5", b"RF 50mm", 400),
        )
        .unwrap();
        std::fs::write(
            &p2,
            jpeg_with_camera_exif(b"Canon", b"Canon EOS R5", b"RF 50mm", 400),
        )
        .unwrap();

        // Put ONLY item 1 into folder 77; item 2 is outside folder 77 and unindexed.
        lib.exec_sql_for_test(
            "INSERT INTO folders (id, name, modified_at_ms, sort_order) VALUES (77, 'Canon Shoot', 1, 1);
             INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 77, 0);",
        );
        let cat = crate::fast_catalog::FastCatalog::build_from_conn(lib.aux().conn())
            .expect("build warm catalog");
        lib.install_fresh_catalog_for_test(cat);

        let query = LiveQuery {
            folder: Some(FolderId(77)),
            extra: ExtraQuery {
                exif: ExifFilter {
                    camera_text: "canon".into(),
                    ..ExifFilter::default()
                },
                ..ExtraQuery::default()
            },
            ..LiveQuery::default()
        };
        let snap = lib
            .query_snapshot(&query, None)
            .expect("folder + exif query");
        assert_eq!(snap.ids, vec![1]);

        // Only item 1 (inside the narrowed folder) was lazily probed and persisted!
        // Item 2 (outside folder 77) was NEVER touched!
        assert!(lib.item_exif_for_test(ItemId(1)).is_some());
        assert!(
            lib.item_exif_for_test(ItemId(2)).is_none(),
            "item outside active folder must not be probed during narrowed EXIF query"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_mode_skips_all_sqlite_exif_writes_while_in_memory_lazy_query_still_matches() {
        let (lib, dir) = seeded_library("exif-read-only");
        let images = lib.library_root.clone().unwrap().join("images");
        lib.exec_sql_for_test("UPDATE items SET ext = 'jpg' WHERE id = 1;");
        let p1 = images.join("EAGLE00000001.info/item1.jpg");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::write(
            &p1,
            jpeg_with_camera_exif(b"SONY", b"ILCE-7M4", b"FE 50mm", 800),
        )
        .unwrap();

        let cat =
            crate::fast_catalog::FastCatalog::build_from_conn(lib.aux().conn()).expect("catalog");
        lib.install_fresh_catalog_for_test(cat);
        lib.set_read_only_mode(true);

        // Background backfill step and direct write_exif_rows must perform ZERO SQLite writes.
        assert!(lib.backfill_exif_step(0, 10).unwrap().is_none());
        let row = probe_exif_row_for_path(ItemId(1), &p1, 1000).unwrap();
        assert_eq!(lib.write_exif_rows(&[row]).unwrap(), 0);
        assert!(lib.item_exif_for_test(ItemId(1)).is_none());

        // Lazy query still evaluates in memory and finds item 1 without persisting to SQLite.
        let query = LiveQuery {
            extra: ExtraQuery {
                exif: ExifFilter {
                    camera_text: "sony".into(),
                    ..ExifFilter::default()
                },
                ..ExtraQuery::default()
            },
            ..LiveQuery::default()
        };
        let snap = lib
            .query_snapshot(&query, None)
            .expect("read-only exif query");
        assert_eq!(snap.ids, vec![1]);
        assert!(
            lib.item_exif_for_test(ItemId(1)).is_none(),
            "Read-Only Mode must never write item_exif rows"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uppercase_extension_and_in_place_file_modification_refresh_exif() {
        let (lib, dir) = seeded_library("exif-upper-and-stale");
        let images = lib.library_root.clone().unwrap().join("images");

        // Uppercase "JPG" extension must be indexed by backfill and matched by queries.
        let sony_bytes = jpeg_with_camera_exif(b"SONY", b"ILCE-7M4", b"FE 50mm", 800);
        lib.exec_sql_for_test(&format!(
            "UPDATE items SET ext = 'JPG', size_bytes = {} WHERE id = 1;",
            sony_bytes.len()
        ));
        let p1 = images.join("EAGLE00000001.info/item1.JPG");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::write(&p1, &sony_bytes).unwrap();

        let step = lib
            .backfill_exif_step(0, 10)
            .unwrap()
            .expect("uppercase JPG candidate");
        assert!(step.with_exif >= 1);
        let initial = lib.item_exif_for_test(ItemId(1)).expect("indexed JPG");
        assert_eq!(initial.camera_label.as_deref(), Some("SONY ILCE-7M4"));

        // Overwrite image in-place with different camera EXIF and different byte length.
        let canon_bytes = jpeg_with_camera_exif(
            b"Canon",
            b"Canon EOS R5 Mark II",
            b"RF 85mm F1.2L USM",
            1600,
        );
        assert_ne!(canon_bytes.len(), sony_bytes.len());
        std::fs::write(&p1, &canon_bytes).unwrap();
        lib.exec_sql_for_test(&format!(
            "UPDATE items SET size_bytes = {} WHERE id = 1;",
            canon_bytes.len()
        ));

        // 1. Direct mtime/size staleness check refreshes item_exif immediately.
        let refreshed = lib
            .refresh_item_exif_if_stale(ItemId(1), &p1)
            .expect("refreshed canon exif");
        assert_eq!(
            refreshed.camera_label().as_deref(),
            Some("Canon EOS R5 Mark II")
        );
        assert_eq!(refreshed.iso, Some(1600));

        // 2. Backfill also detects stale file_size mismatch automatically.
        lib.exec_sql_for_test(
            "UPDATE item_exif SET catalog_size = 1, camera_label = 'OLD' WHERE item_id = 1;",
        );
        let re_step = lib
            .backfill_exif_step(0, 10)
            .unwrap()
            .expect("stale-size item re-indexed");
        assert!(re_step.with_exif >= 1);
        let updated = lib.item_exif_for_test(ItemId(1)).expect("re-indexed");
        assert_eq!(
            updated.camera_label.as_deref(),
            Some("Canon EOS R5 Mark II")
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn spawn_exif_backfill_notifying_delivers_waiters_registered_while_running() {
        let (lib, dir) = seeded_library("exif-waiters");
        let images = lib.library_root.clone().unwrap().join("images");
        lib.exec_sql_for_test("UPDATE items SET ext = 'jpg' WHERE id = 1;");
        let p1 = images.join("EAGLE00000001.info/item1.jpg");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::write(
            &p1,
            jpeg_with_camera_exif(b"SONY", b"ILCE-7M4", b"FE 50mm", 800),
        )
        .unwrap();

        let lib = Arc::new(lib);
        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();

        // Simulate startup backfill already in progress when an EXIF view registers a waiter.
        lib.exif_backfill_running.store(true, Ordering::Release);
        LiveLibrary::spawn_exif_backfill_notifying(&lib, move || {
            let _ = tx1.send(());
        });
        assert!(
            rx1.try_recv().is_err(),
            "waiter stays queued until pass completes"
        );

        // Now allow a real pass to run and drain both the queued waiter and the new caller's waiter.
        lib.exif_backfill_running.store(false, Ordering::Release);
        LiveLibrary::spawn_exif_backfill_notifying(&lib, move || {
            let _ = tx2.send(());
        });
        rx1.recv_timeout(Duration::from_secs(5))
            .expect("queued waiter must fire when backfill finishes");
        rx2.recv_timeout(Duration::from_secs(5))
            .expect("second waiter must also fire");

        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_sony(lib: &LiveLibrary, id: u32) -> std::path::PathBuf {
        let path = lib
            .library_root
            .clone()
            .unwrap()
            .join(format!("images/EAGLE{id:08}.info/item{id}.jpg"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            jpeg_with_camera_exif(b"SONY", b"ILCE-7M4", b"FE 50mm", 800),
        )
        .unwrap();
        path
    }

    fn sony_query() -> LiveQuery {
        LiveQuery {
            extra: ExtraQuery {
                exif: ExifFilter {
                    camera_text: "sony".into(),
                    ..ExifFilter::default()
                },
                ..ExtraQuery::default()
            },
            ..LiveQuery::default()
        }
    }

    #[test]
    fn a_catalog_size_that_disagrees_with_the_disk_is_probed_once() {
        let (lib, dir) = seeded_library("exif-size-mismatch");
        lib.exec_sql_for_test(
            "UPDATE items SET ext = 'png';
             UPDATE items SET ext = 'jpg', size_bytes = 7 WHERE id = 1;",
        );
        write_sony(&lib, 1);
        let mut after = 0;
        while let Some(step) = lib.backfill_exif_step(after, 64).unwrap() {
            after = step.last_id;
        }
        let row = lib.item_exif_for_test(ItemId(1)).expect("indexed");
        assert!(row.has_exif && row.file_size != 7);
        let again = lib.backfill_exif_step(0, 64).unwrap();
        assert!(
            again.is_none_or(|step| step.indexed == 0),
            "an indexed item must not be probed again: {again:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unlocked_folders_are_indexed_and_relocked_ones_are_not() {
        let (lib, dir) = seeded_library("exif-unlocked");
        lib.exec_sql_for_test(
            "UPDATE items SET ext = 'jpg' WHERE id IN (1, 2);
             INSERT INTO folders (id, name, modified_at_ms, sort_order, eagle_extra_json)
             VALUES (98, 'Open Vault', 1, 1, '{\"password\":\"a\"}'),
                    (99, 'Shut Vault', 1, 1, '{\"password\":\"b\"}');
             INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 98, 0), (2, 99, 0);",
        );
        write_sony(&lib, 1);
        write_sony(&lib, 2);
        let run = || {
            let mut after = 0;
            while let Some(step) = lib.backfill_exif_step(after, 64).unwrap() {
                after = step.last_id;
            }
        };
        run();
        assert!(lib.item_exif_for_test(ItemId(1)).is_none());
        lib.set_exif_unlocked_folders(&HashSet::from([FolderId(98)]));
        run();
        assert!(lib.item_exif_for_test(ItemId(1)).is_some());
        assert!(lib.item_exif_for_test(ItemId(2)).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_queries_find_every_match_on_the_cold_sql_path() {
        let (lib, dir) = seeded_library("exif-read-only-cold");
        lib.exec_sql_for_test("UPDATE items SET ext = 'jpg' WHERE id IN (1, 2);");
        write_sony(&lib, 1);
        write_sony(&lib, 2);
        lib.set_read_only_mode(true);
        let page = lib
            .query_first_page(&sony_query(), 64, None)
            .expect("cold read-only query");
        let mut ids: Vec<u32> = page.items.iter().map(|i| i.id.0).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
        assert!(lib.item_exif_for_test(ItemId(1)).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_original_is_not_recorded_as_having_no_exif() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        std::fs::write(&path, plain_jpeg()).unwrap();
        assert!(probe_exif_row_for_path(ItemId(1), &path, 1).is_some());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads any file, so there the permission change proves nothing.
        if std::fs::File::open(&path).is_err() {
            assert!(probe_exif_row_for_path(ItemId(1), &path, 1).is_none());
        }
    }

    #[test]
    fn backfill_exif_step_never_locks_aux_conn() {
        let (lib, dir) = seeded_library("exif-no-aux-lock");
        lib.exec_sql_for_test("UPDATE items SET ext = 'jpg' WHERE id = 1;");
        write_sony(&lib, 1);
        let lib = Arc::new(lib);

        // Hold `aux_conn` for the entire duration of `backfill_exif_step` on another thread.
        let _aux_guard = lib.aux_conn.lock().unwrap();
        let worker_lib = Arc::clone(&lib);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let step = worker_lib.backfill_exif_step(0, 64);
            let _ = tx.send(step);
        });
        let step = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("backfill_exif_step must never deadlock on aux_conn")
            .expect("step ok")
            .expect("at least one candidate");
        assert_eq!(step.indexed, 1);
        assert_eq!(step.with_exif, 1);
        handle.join().unwrap();
        drop(_aux_guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_exif_commits_never_trigger_foreign_commit_or_drop_catalog() {
        let (lib, dir) = seeded_library("exif-concurrent-no-foreign");
        lib.exec_sql_for_test("UPDATE items SET ext = 'jpg' WHERE id IN (1, 2);");
        let cat = crate::fast_catalog::FastCatalog::build_from_conn(lib.aux().conn())
            .expect("fast catalog");
        lib.install_fresh_catalog_for_test(cat);
        let lib = Arc::new(lib);

        // Start each read and write together. The next write waits for the preceding
        // read, so even a fast writer cannot finish before the reader gets scheduled.
        let (start_round, rounds) = std::sync::mpsc::sync_channel(0);
        let reader_lib = Arc::clone(&lib);
        let reader = std::thread::spawn(move || {
            for () in rounds {
                let _ = reader_lib.with_fresh_catalog(|c| c.ids.len());
                let _ = reader_lib.cached_folder_covers(&[FolderId(1), FolderId(2)]);
                let _ = reader_lib.current_data_version();
            }
        });

        for i in 0..80i64 {
            let row = ItemExifRow::empty_probe(ItemId(1), 1000 + i, 512, 2000 + i);
            start_round.send(()).expect("catalog reader stopped early");
            let written = lib.write_exif_rows(&[row]).expect("write exif");
            assert_eq!(written, 1);
        }

        drop(start_round);
        reader.join().unwrap();
        assert_eq!(
            lib.foreign_commit_triggers.load(Ordering::Relaxed),
            0,
            "own EXIF bookkeeping commits must NEVER trigger on_foreign_commit"
        );
        assert_eq!(
            lib.foreign_commits.rebuilds.load(Ordering::SeqCst),
            0,
            "own EXIF bookkeeping commits must NEVER drop or rebuild FastCatalog"
        );
        assert!(
            !lib.foreign_commits.is_holding(),
            "own EXIF bookkeeping commits must NEVER put FastCatalog into foreign-commit hold"
        );
        assert!(
            lib.catalog_is_fresh(),
            "FastCatalog must remain warm and fresh after concurrent EXIF bookkeeping commits"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn jpeg_with_gps(lat_ref: &[u8; 2], lat_deg: u32, lon_ref: &[u8; 2], lon_deg: u32) -> Vec<u8> {
        let entry = |tag: u16, ty: u16, count: u32, val: u32| -> [u8; 12] {
            let mut e = [0u8; 12];
            e[0..2].copy_from_slice(&tag.to_le_bytes());
            e[2..4].copy_from_slice(&ty.to_le_bytes());
            e[4..8].copy_from_slice(&count.to_le_bytes());
            e[8..12].copy_from_slice(&val.to_le_bytes());
            e
        };
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: 1 entry (GPSInfoIFDPointer) -> 2 + 12 + 4 = 18 -> GPS IFD at 26
        let gps_off: u32 = 26;
        // GPS IFD at 26: 4 entries -> 2 + 48 + 4 = 54 -> data at 80
        let lat_data_off: u32 = 80;
        let lon_data_off: u32 = 104;
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&entry(0x8825, 4, 1, gps_off));
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), gps_off as usize);

        let inline = |r: &[u8; 2]| u32::from_le_bytes([r[0], r[1], 0, 0]);
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&entry(0x0001, 2, 2, inline(lat_ref)));
        tiff.extend_from_slice(&entry(0x0002, 5, 3, lat_data_off));
        tiff.extend_from_slice(&entry(0x0003, 2, 2, inline(lon_ref)));
        tiff.extend_from_slice(&entry(0x0004, 5, 3, lon_data_off));
        tiff.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(tiff.len(), lat_data_off as usize);
        for (n, d) in [(lat_deg, 1u32), (30, 1), (0, 1)] {
            tiff.extend_from_slice(&n.to_le_bytes());
            tiff.extend_from_slice(&d.to_le_bytes());
        }
        assert_eq!(tiff.len(), lon_data_off as usize);
        for (n, d) in [(lon_deg, 1u32), (30, 1), (0, 1)] {
            tiff.extend_from_slice(&n.to_le_bytes());
            tiff.extend_from_slice(&d.to_le_bytes());
        }

        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .write_image(&[110u8; 4 * 4 * 3], 4, 4, ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        let mut app1 = Vec::new();
        app1.extend_from_slice(&[0xFF, 0xE1]);
        let seg_len = (2 + 6 + tiff.len()) as u16;
        app1.extend_from_slice(&seg_len.to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn upgraded_v24_rows_backfill_gps_once_and_answer_gps_and_bbox_queries() {
        let (lib, dir) = seeded_library("exif-gps-v24-backfill");
        let images = lib.library_root.clone().unwrap().join("images");
        let tokyo = jpeg_with_gps(b"N\0", 35, b"E\0", 139); // 35.5, 139.5
        let plain = plain_jpeg();
        // Item 1 = Tokyo geotagged jpg, Item 2 = plain jpg, Item 3 = video (non-EXIF).
        lib.exec_sql_for_test(&format!(
            "DELETE FROM items WHERE id > 3;
             UPDATE items SET ext = 'jpg', kind = 'image', size_bytes = {} WHERE id = 1;
             UPDATE items SET ext = 'jpg', kind = 'image', size_bytes = {} WHERE id = 2;
             UPDATE items SET ext = 'mp4', kind = 'video', size_bytes = 512 WHERE id = 3;
             INSERT INTO item_exif (item_id, file_mtime_ns, file_size, catalog_size, has_exif, camera_label, gps_probed, indexed_at_ms)
             VALUES (1, 1, {}, {}, 1, 'SONY ILCE-7M4', 0, 100),
                    (2, 1, {}, {}, 0, NULL, 0, 100);",
            tokyo.len(),
            plain.len(),
            tokyo.len(),
            tokyo.len(),
            plain.len(),
            plain.len(),
        ));
        let p1 = images.join("EAGLE00000001.info/item1.jpg");
        let p2 = images.join("EAGLE00000002.info/item2.jpg");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::create_dir_all(p2.parent().unwrap()).unwrap();
        std::fs::write(&p1, &tokyo).unwrap();
        std::fs::write(&p2, &plain).unwrap();

        // Incremental backfill picks up pre-v25 rows (gps_probed = 0) and populates GPS.
        let step = lib
            .backfill_exif_step(0, 10)
            .unwrap()
            .expect("v24 unprobed rows");
        assert_eq!(step.indexed, 2);

        let r1 = lib.item_exif_for_test(ItemId(1)).expect("item 1");
        assert!(r1.gps_probed);
        assert_eq!(r1.gps_lat, Some(35.5));
        assert_eq!(r1.gps_lon, Some(139.5));

        let r2 = lib.item_exif_for_test(ItemId(2)).expect("item 2");
        assert!(r2.gps_probed);
        assert!(r2.gps_lat.is_none());

        // Re-running backfill after restart scans ZERO already-probed v25 rows!
        let reopened = LiveLibrary::open(&lib.db_path).expect("reopen");
        assert!(
            reopened.backfill_exif_step(0, 10).unwrap().is_none(),
            "already-probed v25 rows must not be re-scanned on restart"
        );

        // Verify search DSL (`has:gps`, `-has:gps`, `bbox:`) on BOTH warm FastCatalog AND cold SQL!
        for warm in [true, false] {
            let test_lib = LiveLibrary::open(&lib.db_path).expect("open");
            if warm {
                let cat = crate::fast_catalog::FastCatalog::build_from_conn(test_lib.aux().conn())
                    .expect("catalog");
                test_lib.install_fresh_catalog_for_test(cat);
            }
            let run = |search: &str| -> Vec<u32> {
                let mut ids = test_lib
                    .query_snapshot(
                        &LiveQuery {
                            search: search.to_string(),
                            ..LiveQuery::default()
                        },
                        None,
                    )
                    .expect("query")
                    .ids;
                ids.sort_unstable();
                ids
            };
            assert_eq!(run("has:gps"), vec![1], "warm={warm} has:gps");
            assert_eq!(run("-has:gps"), vec![2, 3], "warm={warm} -has:gps");
            assert_eq!(
                run("bbox:35.0,139.0,36.0,140.0"),
                vec![1],
                "warm={warm} in bbox"
            );
            assert!(
                run("bbox:48.0,2.0,49.0,3.0").is_empty(),
                "warm={warm} out of bbox"
            );
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn query_snapshot_arc_invalidates_after_write_exif_rows_for_gps_queries() {
        let (lib, dir) = seeded_library("exif-gps-cache-invalidation");
        lib.exec_sql_for_test(
            "DELETE FROM items WHERE id > 2;
             UPDATE items SET ext = 'jpg', kind = 'image', size_bytes = 512 WHERE id IN (1, 2);",
        );
        // Seed both rows as already probed without GPS so queries do not hit disk.
        let r1_no_gps = ItemExifRow::empty_probe(ItemId(1), 10, 512, 100);
        let r2_no_gps = ItemExifRow::empty_probe(ItemId(2), 10, 512, 100);
        lib.write_exif_rows(&[r1_no_gps, r2_no_gps])
            .expect("seed empty probes");

        let cat = crate::fast_catalog::FastCatalog::build_from_conn(lib.aux().conn())
            .expect("build catalog");
        lib.install_fresh_catalog_for_test(cat);

        let has_gps_q = LiveQuery {
            search: "has:gps".into(),
            ..LiveQuery::default()
        };
        let no_gps_q = LiveQuery {
            search: "-has:gps".into(),
            ..LiveQuery::default()
        };

        // Before GPS backfill writes: item 1 & 2 have no GPS.
        assert!(
            lib.query_snapshot_arc(&has_gps_q, None)
                .unwrap()
                .ids
                .is_empty()
        );
        let mut before_neg = lib.query_snapshot_arc(&no_gps_q, None).unwrap().ids.clone();
        before_neg.sort_unstable();
        assert_eq!(before_neg, vec![1, 2]);

        // Also verify catalog_match_count defers to SQL (returns None) for typed GPS queries.
        assert_eq!(lib.catalog_match_count(&has_gps_q), None);
        assert_eq!(lib.catalog_match_count(&no_gps_q), None);

        // Now backfill GPS onto item 1 via write_exif_rows (bookkeeping commit).
        let mut r1_gps = ItemExifRow::empty_probe(ItemId(1), 10, 512, 200);
        r1_gps.has_exif = true;
        r1_gps.gps_lat = Some(35.6762);
        r1_gps.gps_lon = Some(139.6503);
        lib.write_exif_rows(&[r1_gps]).expect("write gps");

        // Cached query_snapshot_arc MUST immediately reflect item 1 having GPS!
        assert_eq!(
            lib.query_snapshot_arc(&has_gps_q, None).unwrap().ids,
            vec![1]
        );
        assert_eq!(
            lib.query_snapshot_arc(&no_gps_q, None).unwrap().ids,
            vec![2]
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_gps_queries_match_without_writing_sqlite() {
        let (lib, dir) = seeded_library("exif-gps-read-only");
        let images = lib.library_root.clone().unwrap().join("images");
        let tokyo = jpeg_with_gps(b"N\0", 35, b"E\0", 139);
        let plain = plain_jpeg();
        lib.exec_sql_for_test(&format!(
            "DELETE FROM items WHERE id > 3;
             UPDATE items SET ext = 'jpg', kind = 'image', size_bytes = {} WHERE id = 1;
             UPDATE items SET ext = 'jpg', kind = 'image', size_bytes = {} WHERE id = 2;
             UPDATE items SET ext = 'mp4', kind = 'video', size_bytes = 512 WHERE id = 3;",
            tokyo.len(),
            plain.len(),
        ));
        let p1 = images.join("EAGLE00000001.info/item1.jpg");
        let p2 = images.join("EAGLE00000002.info/item2.jpg");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::create_dir_all(p2.parent().unwrap()).unwrap();
        std::fs::write(&p1, &tokyo).unwrap();
        std::fs::write(&p2, &plain).unwrap();

        for warm in [true, false] {
            let ro = LiveLibrary::open(&lib.db_path).expect("open");
            if warm {
                let cat = crate::fast_catalog::FastCatalog::build_from_conn(ro.aux().conn())
                    .expect("catalog");
                ro.install_fresh_catalog_for_test(cat);
            }
            ro.set_read_only_mode(true);

            let run = |search: &str| -> Vec<u32> {
                let mut ids = ro
                    .query_snapshot(
                        &LiveQuery {
                            search: search.into(),
                            ..LiveQuery::default()
                        },
                        None,
                    )
                    .expect("read-only gps query")
                    .ids;
                ids.sort_unstable();
                ids
            };
            assert_eq!(run("has:gps"), vec![1], "warm={warm} has:gps");
            assert_eq!(run("-has:gps"), vec![2, 3], "warm={warm} -has:gps");
            assert_eq!(
                run("bbox:35.0,139.0,36.0,140.0"),
                vec![1],
                "warm={warm} bbox"
            );
            assert!(ro.item_exif_for_test(ItemId(1)).is_none());
            assert!(ro.item_exif_for_test(ItemId(2)).is_none());
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn v24_gps_backfill_skips_locked_folders_until_unlocked() {
        let (lib, dir) = seeded_library("exif-gps-v24-locked");
        let images = lib.library_root.clone().unwrap().join("images");
        let tokyo = jpeg_with_gps(b"N\0", 35, b"E\0", 139);
        lib.exec_sql_for_test(&format!(
            "DELETE FROM items WHERE id > 1;
             UPDATE items SET ext = 'jpg', kind = 'image', size_bytes = {} WHERE id = 1;
             INSERT INTO folders (id, name, modified_at_ms, sort_order, eagle_extra_json)
             VALUES (99, 'Locked Trips', 1, 1, '{{\"password\":\"secret\"}}');
             INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 99, 0);
             INSERT INTO item_exif (item_id, file_mtime_ns, file_size, catalog_size, has_exif, camera_label, gps_probed, indexed_at_ms)
             VALUES (1, 1, {}, {}, 1, 'SONY ILCE-7M4', 0, 100);",
            tokyo.len(),
            tokyo.len(),
            tokyo.len(),
        ));
        let p1 = images.join("EAGLE00000001.info/item1.jpg");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::write(&p1, &tokyo).unwrap();

        // While locked, backfill must NOT touch the pre-v25 row (`gps_probed = 0` stays 0).
        assert!(lib.backfill_exif_step(0, 10).unwrap().is_none());
        let before = lib.item_exif_for_test(ItemId(1)).expect("row1");
        assert!(!before.gps_probed);
        assert!(before.gps_lat.is_none());

        // Once unlocked, backfill probes GPS and sets gps_probed = true.
        lib.set_exif_unlocked_folders(&HashSet::from([FolderId(99)]));
        let step = lib
            .backfill_exif_step(0, 10)
            .unwrap()
            .expect("unlocked candidate");
        assert_eq!(step.indexed, 1);
        let after = lib.item_exif_for_test(ItemId(1)).expect("row1 updated");
        assert!(after.gps_probed);
        assert_eq!(after.gps_lat, Some(35.5));
        assert_eq!(after.gps_lon, Some(139.5));

        let _ = std::fs::remove_dir_all(dir);
    }
}
