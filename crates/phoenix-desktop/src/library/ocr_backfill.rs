//! Priority-scheduled, non-blocking background OCR indexing (`item_ocr`, schema v23/v24).
//!
//! Uses [`phoenix_ai::scheduler::BackfillQueue`] with `ViewportNow` > `CurrentFolder` >
//! `BackgroundIdle` priority tiers and retry caps. All image decoding and OS OCR inference run
//! on a dedicated background worker thread outside any SQLite write transaction. Background
//! results are buffered into bounded batches and committed via `upsert_item_ocr_batch` inside a
//! single bookkeeping transaction so restarts never re-scan unchanged or textless images while
//! minimizing SQLite writer lock contention.
//!
//! Respects Read-Only Mode (skips all SQLite writes and background worker runs) and locked-folder
//! privacy (excludes password-protected folders that are not unlocked this session).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use phoenix_ai::ocr::{
    NativeOcrEngine, OcrAvailability, OcrEngine, OcrError, OcrLanguageInfo, enqueue_ocr_job,
};
use phoenix_ai::scheduler::{BackfillJob, BackfillPriority, BackfillQueue, SchedulerConfig};
use phoenix_core::{FolderId, ItemId, Locale, MediaKind, Result};
use phoenix_db::ocr::{ItemOcrRow, OCR_CAPABLE_EXTS_SQL, OCR_STALE_SQL, OcrProgressCounts};
use rusqlite::OptionalExtension;
use rusqlite::types::Value;

use super::exif_backfill::{file_mtime_and_size, locked_folders_clause};
use super::{LiveLibrary, now_ms, open_read_only, storage_err};

/// Maximum background-idle candidates queued per scan pass.
const OCR_SEED_BATCH: usize = 256;
/// Maximum extracted background OCR rows buffered before committing in one writer transaction.
pub(crate) const OCR_COMMIT_BATCH: usize = 16;
/// Maximum time extracted background OCR rows stay buffered before flushing to SQLite.
const OCR_COMMIT_MAX_AGE: Duration = Duration::from_secs(2);
/// Number of quick commit retries before re-queuing a batch on transient SQLite writer errors.
const OCR_COMMIT_RETRIES: usize = 2;
/// Pause between OCR jobs so interactive scrolling, search, and imports stay responsive.
const OCR_STEP_PAUSE: Duration = Duration::from_millis(25);
/// Run a passive WAL checkpoint after this many OCR rows are committed.
const OCR_CHECKPOINT_EVERY: usize = 16;

/// Snapshot of OCR backfill configuration, engine availability, and progress for Settings UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrBackfillStatus {
    pub enabled: bool,
    pub paused: bool,
    pub running: bool,
    /// `true` once the host OCR engine environment has been probed at least once.
    pub probed: bool,
    pub available: bool,
    pub engine_label: String,
    pub setup_hint: Option<String>,
    pub languages: Option<OcrLanguageInfo>,
    pub total_eligible: u64,
    pub indexed: u64,
    pub with_text: u64,
    pub pending: usize,
    pub in_flight: usize,
    pub completed: u64,
    pub failed: u64,
}

impl Default for OcrBackfillStatus {
    fn default() -> Self {
        Self {
            enabled: true,
            paused: false,
            running: false,
            probed: false,
            available: false,
            engine_label: String::new(),
            setup_hint: None,
            languages: None,
            total_eligible: 0,
            indexed: 0,
            with_text: 0,
            pending: 0,
            in_flight: 0,
            completed: 0,
            failed: 0,
        }
    }
}

/// Shared scheduler state owned by [`LiveLibrary`].
pub(crate) struct OcrBackfillState {
    pub(crate) queue: BackfillQueue,
    pub(crate) enabled: bool,
    pub(crate) engine: Arc<dyn OcrEngine>,
    cached_availability: Option<OcrAvailability>,
    cached_languages: Option<OcrLanguageInfo>,
    pub(crate) counts: OcrProgressCounts,
    generation: u64,
    running: bool,
    scan_requested: bool,
    wake_requested: bool,
    flush_requested: bool,
}

impl OcrBackfillState {
    /// Builds an unprobed OCR state around `engine` without running any availability or
    /// language-pack probes.
    fn from_engine(engine: Arc<dyn OcrEngine>) -> Self {
        Self {
            queue: BackfillQueue::new(SchedulerConfig {
                max_concurrency: OCR_COMMIT_BATCH,
                max_retries: 2,
                idle_only: false,
                paused: false,
            }),
            enabled: true,
            engine,
            cached_availability: None,
            cached_languages: None,
            counts: OcrProgressCounts::default(),
            generation: 0,
            running: false,
            scan_requested: false,
            wake_requested: false,
            flush_requested: false,
        }
    }
}

impl Default for OcrBackfillState {
    fn default() -> Self {
        Self::from_engine(Arc::new(NativeOcrEngine::new()))
    }
}

/// Outcome of processing one claimed OCR job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OcrJobOutcome {
    /// Extracted text (or empty negative marker) persisted to `item_ocr`.
    Indexed { item_id: ItemId, text: String },
    /// Skipped because the item was already fresh, ineligible, trashed, or read-only.
    Skipped,
    /// Transient error: job was re-queued (or dead-lettered if retries exhausted).
    FailedTransient(String),
    /// OCR engine is unavailable on this host; caller should stop background scanning.
    EngineUnavailable(String),
}

#[derive(Debug, PartialEq, Eq)]
struct OcrSource {
    eagle_id: String,
    name: String,
    ext: String,
    size: i64,
}

#[derive(Debug, Clone, Copy)]
struct PriorOcrMeta {
    file_mtime_ns: i64,
    file_size: u64,
    catalog_size: Option<i64>,
}

struct PreparedOcrRow {
    source: OcrSource,
    path: PathBuf,
    row: ItemOcrRow,
}

enum ExtractOutcome {
    Ready(PreparedOcrRow),
    Done(OcrJobOutcome),
}

impl LiveLibrary {
    /// Replaces the OCR engine (for deterministic unit/integration tests without OS OCR).
    #[cfg(test)]
    pub(crate) fn set_ocr_engine_for_test(&self, engine: Arc<dyn OcrEngine>) {
        let avail = engine.availability();
        let langs = if avail.is_available() {
            engine.language_info()
        } else {
            None
        };
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        state.engine = engine;
        state.cached_availability = Some(avail);
        state.cached_languages = langs;
    }

    /// Replaces the OCR engine without probing it, leaving `cached_availability` as `None`.
    #[cfg(test)]
    pub(crate) fn set_ocr_engine_unprobed_for_test(&self, engine: Arc<dyn OcrEngine>) {
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        state.engine = engine;
        state.cached_availability = None;
        state.cached_languages = None;
    }

    /// Re-probes the host OCR engine availability and installed language packs off the UI lock
    /// and updates the cached snapshot read by [`Self::ocr_status`].
    /// Returns `(availability, became_available_and_should_wake)`.
    pub fn refresh_ocr_environment_with_transition(&self) -> (OcrAvailability, bool) {
        let engine = {
            let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&state.engine)
        };
        let avail = engine.availability();
        let langs = if avail.is_available() {
            engine.language_info()
        } else {
            None
        };
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        let was_unavailable = state
            .cached_availability
            .as_ref()
            .is_some_and(|prev| !prev.is_available());
        state.cached_availability = Some(avail.clone());
        state.cached_languages = langs;
        let became_available = was_unavailable && avail.is_available();
        let should_wake = if became_available && state.enabled && !self.is_read_only() {
            state.queue.resume();
            state.scan_requested = true;
            state.wake_requested = true;
            true
        } else {
            false
        };
        (avail, should_wake)
    }

    /// Re-probes the host OCR engine availability and installed language packs off the UI lock
    /// and updates the cached snapshot read by [`Self::ocr_status`].
    pub fn refresh_ocr_environment(&self) -> OcrAvailability {
        self.refresh_ocr_environment_with_transition().0
    }

    /// Returns the host OCR engine's availability (probing and refreshing the cached snapshot).
    pub fn ocr_availability(&self) -> OcrAvailability {
        self.refresh_ocr_environment()
    }

    /// Updates Linux Tesseract language preferences and active UI locale on the engine without
    /// spawning subprocesses. Callers should trigger an off-thread `refresh_ocr_environment` (or
    /// `set_ocr_languages` off the UI thread) to refresh cached language info.
    pub fn set_ocr_language_prefs_only(&self, languages: &[String], ui_locale: Locale) {
        let engine = {
            let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&state.engine)
        };
        engine.set_language_preferences(languages, ui_locale);
    }

    /// Updates Linux Tesseract language preferences and active UI locale on the engine, then
    /// refreshes cached language info.
    pub fn set_ocr_languages(&self, languages: &[String], ui_locale: Locale) {
        self.set_ocr_language_prefs_only(languages, ui_locale);
        let _ = self.refresh_ocr_environment();
    }

    /// Re-queues all dead-lettered OCR jobs with fresh retry budgets and resets the failed count.
    /// Returns the number of jobs moved back to pending. No-op in Read-Only Mode or when the
    /// local OCR engine is unavailable (reads cached availability so UI callers never block).
    pub fn retry_failed_ocr(&self) -> usize {
        if self.is_read_only() {
            return 0;
        }
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        if !state
            .cached_availability
            .as_ref()
            .is_some_and(OcrAvailability::is_available)
        {
            return 0;
        }
        let retried = state.queue.retry_dead_letter();
        if retried > 0 {
            state.queue.resume();
            state.wake_requested = true;
        }
        retried
    }

    /// Clears all persisted `item_ocr` rows, resets in-memory queue/counters, and prepares for a
    /// fresh background scan. Blocked in Read-Only Mode or when the OCR engine is unavailable.
    pub fn reindex_ocr(&self) -> Result<usize> {
        if self.is_read_only() {
            return Ok(0);
        }
        if !self.refresh_ocr_environment().is_available() {
            return Ok(0);
        }
        let mut db = self.lock_writer_ready()?;
        if self.is_read_only() {
            return Ok(0);
        }
        let removed = Self::with_backfill_pragmas(&mut db, |db| {
            let (removed, _) = self.run_bookkeeping_tx(db, |tx| {
                let removed = phoenix_db::ocr::clear_all_item_ocr(tx)?;
                Ok((removed > 0, removed))
            })?;
            Ok::<_, phoenix_core::PhoenixError>(removed)
        })?;
        // Bump generation and reset queue BEFORE releasing the SQLite writer lock so any
        // in-flight OCR worker blocked on `lock_writer_ready` sees the new generation and drops
        // its pre-reindex rows instead of writing stale results back into the cleared table.
        {
            let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            state.generation = state.generation.wrapping_add(1);
            state.queue.reset_for_reindex();
            if state.enabled {
                state.queue.resume();
                state.scan_requested = true;
                state.wake_requested = true;
            }
            state.counts.indexed = 0;
            state.counts.with_text = 0;
        }
        drop(db);
        let _ = self.refresh_ocr_counts();
        Ok(removed)
    }

    /// Enables or disables automatic background OCR indexing.
    pub fn set_ocr_enabled(&self, enabled: bool) {
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.enabled == enabled {
            return;
        }
        state.enabled = enabled;
        if !enabled {
            state.queue.pause();
        } else {
            state.queue.resume();
        }
    }

    /// Pauses or resumes background OCR indexing without disabling the preference.
    pub fn set_ocr_paused(&self, paused: bool) {
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        if paused {
            state.queue.pause();
        } else {
            state.queue.resume();
        }
    }

    /// Current OCR backfill status and progress counts for Settings UI (reads cached availability
    /// and counts so UI render frames never spawn subprocesses or run SQLite queries).
    pub fn ocr_status(&self) -> OcrBackfillStatus {
        let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        let probed = state.cached_availability.is_some();
        let (available, engine_label, setup_hint) = match &state.cached_availability {
            Some(avail) => (
                avail.is_available(),
                avail.label().to_string(),
                avail.setup_hint().map(ToString::to_string),
            ),
            None => (false, String::new(), None),
        };
        let snap = state.queue.progress_snapshot();
        OcrBackfillStatus {
            enabled: state.enabled,
            paused: state.queue.config().paused,
            running: state.running,
            probed,
            available,
            engine_label,
            setup_hint,
            languages: state.cached_languages.clone(),
            total_eligible: state.counts.total_eligible,
            indexed: state.counts.indexed,
            with_text: state.counts.with_text,
            pending: snap.pending,
            in_flight: snap.in_flight,
            completed: snap.completed,
            failed: snap.failed,
        }
    }

    /// Refreshes cached `item_ocr` progress counts from SQLite (using a dedicated read connection).
    pub fn refresh_ocr_counts(&self) -> Result<OcrProgressCounts> {
        let conn = open_read_only(&self.db_path)?;
        let counts = phoenix_db::ocr::ocr_progress_counts(&conn)?;
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        state.counts = counts;
        Ok(counts)
    }

    /// Enqueues `ids` into the OCR [`BackfillQueue`] at `priority` (promoting existing lower-tier
    /// jobs such as `BackgroundIdle` -> `ViewportNow`).
    pub fn enqueue_ocr_items(&self, ids: &[ItemId], priority: BackfillPriority) {
        if ids.is_empty() || self.is_read_only() {
            return;
        }
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        if priority == BackfillPriority::ViewportNow {
            state.flush_requested = true;
        }
        for &id in ids {
            enqueue_ocr_job(&mut state.queue, id, priority);
        }
    }

    /// Called by the detail worker. A selected image can have changed in place without
    /// changing catalog size. Queue the replacement without deleting a concurrent fresh row.
    pub(crate) fn queue_selected_ocr_if_stale(&self, item_id: ItemId, path: &Path) -> Result<bool> {
        if self.is_read_only() {
            return Ok(false);
        }
        {
            let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.enabled || state.queue.config().paused {
                return Ok(false);
            }
        }
        let Some((mtime_ns, file_size)) = file_mtime_and_size(path) else {
            return Ok(false);
        };
        let conn = open_read_only(&self.db_path)?;
        if phoenix_db::ocr::get_item_ocr(&conn, item_id)?
            .is_some_and(|row| row.matches_file(mtime_ns, file_size))
            || !self.ocr_availability().is_available()
        {
            return Ok(false);
        }
        self.enqueue_ocr_items(&[item_id], BackfillPriority::ViewportNow);
        Ok(true)
    }

    /// Seeds up to `limit` unindexed/stale active unlocked still images into `BackfillQueue` at
    /// `BackgroundIdle` priority.
    pub(crate) fn seed_ocr_background_batch(
        &self,
        conn: &rusqlite::Connection,
        after: &mut i64,
        limit: usize,
    ) -> Result<usize> {
        let unlocked = self
            .exif_unlocked_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let locked = phoenix_db::folders::locked_folder_ids_in_conn(conn, &unlocked)?;
        let mut binds = vec![Value::Integer(*after), Value::Integer(limit as i64)];
        let locked_sql = locked_folders_clause(&locked, &mut binds)
            .map(|c| format!(" AND {c}"))
            .unwrap_or_default();
        let sql = format!(
            "SELECT i.id
             FROM items i
             LEFT JOIN item_ocr io ON io.item_id = i.id
             WHERE i.id > ?1
               AND i.trashed_at_ms IS NULL
               AND i.kind = 'image'
               AND LOWER(i.ext) IN {OCR_CAPABLE_EXTS_SQL}
               AND {OCR_STALE_SQL}
               {locked_sql}
             ORDER BY i.id
             LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
        let ids: Vec<i64> = stmt
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| r.get(0))
            .map_err(storage_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(storage_err)?;
        let count = ids.len();
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&last) = ids.last() {
            *after = last;
        }
        for id in ids {
            if let Ok(uid) = u32::try_from(id) {
                enqueue_ocr_job(
                    &mut state.queue,
                    ItemId(uid),
                    BackfillPriority::BackgroundIdle,
                );
            }
        }
        Ok(count)
    }

    /// Runs OCR for one item synchronously (caller must be off the UI thread and not hold any
    /// SQLite write transaction). Persists positive or negative marker in `item_ocr`.
    pub(crate) fn run_ocr_for_item_now(
        &self,
        item_id: ItemId,
        force: bool,
    ) -> Result<OcrJobOutcome> {
        if self.is_read_only() {
            return Ok(OcrJobOutcome::Skipped);
        }
        let engine = {
            let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&state.engine)
        };
        if !engine.availability().is_available() {
            return Ok(OcrJobOutcome::EngineUnavailable(
                engine.availability().label().to_string(),
            ));
        }
        let conn = open_read_only(&self.db_path)?;
        self.process_ocr_item_on(&conn, item_id, engine.as_ref(), force)
    }

    /// Claims and processes one job from the priority [`BackfillQueue`].
    #[cfg(test)]
    pub(crate) fn run_next_ocr_job_on(
        &self,
        conn: &rusqlite::Connection,
        host_is_idle: bool,
    ) -> Result<Option<(BackfillJob, OcrJobOutcome)>> {
        if self.is_read_only() {
            return Ok(None);
        }
        let (job, engine) = {
            let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.enabled {
                return Ok(None);
            }
            let batch = state.queue.claim_batch(1, host_is_idle);
            let Some(job) = batch.into_iter().next() else {
                return Ok(None);
            };
            (job, Arc::clone(&state.engine))
        };

        // Every claimed job must release its slot, including SQLite read/write errors.
        let outcome = self
            .process_ocr_item_on(conn, job.item_id, engine.as_ref(), false)
            .unwrap_or_else(|err| OcrJobOutcome::FailedTransient(err.to_string()));
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        match &outcome {
            OcrJobOutcome::Indexed { .. } | OcrJobOutcome::Skipped => {
                state.queue.mark_succeeded(&job);
            }
            OcrJobOutcome::FailedTransient(_) => {
                state.queue.mark_failed(&job);
            }
            OcrJobOutcome::EngineUnavailable(_) => {
                // Pause automatic indexing until the engine is available again.
                state.queue.mark_failed(&job);
                state.queue.pause();
            }
        }
        Ok(Some((job, outcome)))
    }

    fn ocr_unlocked_snapshot(&self) -> HashSet<FolderId> {
        self.exif_unlocked_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn ocr_locked_folders(
        conn: &rusqlite::Connection,
        unlocked: &HashSet<FolderId>,
    ) -> Result<Vec<FolderId>> {
        Ok(
            phoenix_db::folders::locked_folder_ids_in_conn(conn, unlocked)?
                .into_iter()
                .collect(),
        )
    }

    /// Reads an item's source metadata alongside its existing `item_ocr` freshness state in one
    /// query, skipping items that belong to any folder in `locked_folders`.
    fn load_ocr_source_and_prior(
        conn: &rusqlite::Connection,
        item_id: ItemId,
        locked_folders: &[FolderId],
    ) -> Result<Option<(OcrSource, Option<PriorOcrMeta>)>> {
        if !locked_folders.is_empty()
            && !phoenix_db::folders::locked_item_ids_among_in_conn(
                conn,
                &[item_id],
                locked_folders,
            )?
            .is_empty()
        {
            return Ok(None);
        }
        conn.prepare_cached(
            "SELECT i.eagle_id, i.name, i.ext, i.size_bytes,
                    io.file_mtime_ns, io.file_size, io.catalog_size
             FROM items i
             LEFT JOIN item_ocr io ON io.item_id = i.id
             WHERE i.id = ?1 AND i.trashed_at_ms IS NULL AND i.kind = 'image'",
        )
        .map_err(storage_err)?
        .query_row([item_id.0], |r| {
            let source = OcrSource {
                eagle_id: r.get(0)?,
                name: r.get(1)?,
                ext: r.get(2)?,
                size: r.get(3)?,
            };
            let prior = match r.get::<_, Option<i64>>(4)? {
                Some(file_mtime_ns) => Some(PriorOcrMeta {
                    file_mtime_ns,
                    file_size: r.get::<_, i64>(5)?.max(0) as u64,
                    catalog_size: r.get(6)?,
                }),
                None => None,
            };
            Ok((source, prior))
        })
        .optional()
        .map_err(storage_err)
    }

    /// Loads current active image sources and existing `item_ocr` freshness flags for a batch of
    /// unlocked `item_ids` in one query inside the commit transaction.
    fn load_current_ocr_sources_in_tx(
        tx: &rusqlite::Transaction<'_>,
        item_ids: &[ItemId],
    ) -> Result<HashMap<ItemId, (OcrSource, bool, bool)>> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let raw_ids: Vec<u32> = item_ids.iter().map(|id| id.0).collect();
        let ids_json = serde_json::to_string(&raw_ids).map_err(|e| {
            phoenix_core::PhoenixError::Storage(format!("encode ocr item ids: {e}"))
        })?;
        let mut stmt = tx
            .prepare_cached(
                "SELECT i.id, i.eagle_id, i.name, i.ext, i.size_bytes,
                        io.catalog_size, io.has_text
                 FROM items i
                 LEFT JOIN item_ocr io ON io.item_id = i.id
                 WHERE i.id IN (SELECT CAST(value AS INTEGER) FROM json_each(?1))
                   AND i.trashed_at_ms IS NULL
                   AND i.kind = 'image'",
            )
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([ids_json], |r| {
                let size: i64 = r.get(4)?;
                let catalog_size: Option<i64> = r.get(5)?;
                let has_text: Option<i64> = r.get(6)?;
                let prior_fresh_indexed = catalog_size == Some(size);
                let prior_fresh_with_text = prior_fresh_indexed && has_text.is_some_and(|v| v != 0);
                Ok((
                    ItemId(r.get::<_, u32>(0)?),
                    (
                        OcrSource {
                            eagle_id: r.get(1)?,
                            name: r.get(2)?,
                            ext: r.get(3)?,
                            size,
                        },
                        prior_fresh_indexed,
                        prior_fresh_with_text,
                    ),
                ))
            })
            .map_err(storage_err)?;
        let mut map = HashMap::with_capacity(item_ids.len());
        for row in rows {
            let (id, entry) = row.map_err(storage_err)?;
            map.insert(id, entry);
        }
        Ok(map)
    }

    /// Runs OCR extraction for one item outside any SQLite write transaction.
    fn extract_ocr_item_on(
        &self,
        conn: &rusqlite::Connection,
        item_id: ItemId,
        engine: &dyn OcrEngine,
        force: bool,
        locked_folders: &[FolderId],
    ) -> Result<ExtractOutcome> {
        let Some((source, prior)) = Self::load_ocr_source_and_prior(conn, item_id, locked_folders)?
        else {
            return Ok(ExtractOutcome::Done(OcrJobOutcome::Skipped));
        };
        if !phoenix_db::ocr::is_ocr_capable_ext(&source.ext) {
            return Ok(ExtractOutcome::Done(OcrJobOutcome::Skipped));
        }
        let Some(path) =
            self.resolve_original_asset_only_on_disk(&source.eagle_id, &source.name, &source.ext)
        else {
            return Ok(ExtractOutcome::Done(OcrJobOutcome::FailedTransient(
                format!("original file missing for item {}", item_id.0),
            )));
        };
        let Some((file_mtime_ns, file_size)) = file_mtime_and_size(&path) else {
            return Ok(ExtractOutcome::Done(OcrJobOutcome::FailedTransient(
                format!("file metadata unavailable for {}", path.display()),
            )));
        };

        let prior_fresh_indexed = prior
            .as_ref()
            .is_some_and(|p| p.catalog_size == Some(source.size));
        if !force
            && prior_fresh_indexed
            && prior
                .as_ref()
                .is_some_and(|p| p.file_mtime_ns == file_mtime_ns && p.file_size == file_size)
        {
            return Ok(ExtractOutcome::Done(OcrJobOutcome::Skipped));
        }

        // Run native OS OCR outside any SQLite transaction.
        let stamped_at = now_ms();
        let row = match engine.extract_text(&path) {
            Ok(text) => ItemOcrRow::from_extracted(
                item_id,
                file_mtime_ns,
                file_size,
                &text,
                engine.engine_id(),
                stamped_at,
            ),
            Err(OcrError::Unsupported(_)) => ItemOcrRow::empty_probe(
                item_id,
                file_mtime_ns,
                file_size,
                engine.engine_id(),
                stamped_at,
            ),
            Err(OcrError::Transient(msg)) => {
                return Ok(ExtractOutcome::Done(OcrJobOutcome::FailedTransient(msg)));
            }
            Err(OcrError::Unavailable(msg)) => {
                return Ok(ExtractOutcome::Done(OcrJobOutcome::EngineUnavailable(msg)));
            }
        };

        Ok(ExtractOutcome::Ready(PreparedOcrRow { source, path, row }))
    }

    /// Re-verifies read-only mode, file freshness, locked-folder privacy, and item state for a
    /// batch of prepared OCR outputs, then commits all valid rows via `upsert_item_ocr_batch`
    /// inside a single `with_backfill_pragmas` + `run_bookkeeping_tx` call.
    fn commit_ocr_batch(
        &self,
        prepared: &[PreparedOcrRow],
        force: bool,
        expected_gen: Option<u64>,
    ) -> Result<Vec<OcrJobOutcome>> {
        if prepared.is_empty() {
            return Ok(Vec::new());
        }
        let mut db = self.lock_writer_ready()?;
        {
            let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_read_only()
                || (!force && !state.enabled)
                || expected_gen.is_some_and(|g| state.generation != g)
            {
                return Ok(vec![OcrJobOutcome::Skipped; prepared.len()]);
            }
        }

        let mut outcomes: Vec<Option<OcrJobOutcome>> = vec![None; prepared.len()];
        let mut live_indices = Vec::with_capacity(prepared.len());
        for (idx, item) in prepared.iter().enumerate() {
            if file_mtime_and_size(&item.path) != Some((item.row.file_mtime_ns, item.row.file_size))
            {
                outcomes[idx] = Some(OcrJobOutcome::FailedTransient(
                    "Image changed during OCR".into(),
                ));
            } else {
                live_indices.push(idx);
            }
        }

        if !live_indices.is_empty() {
            let (tx_outcomes, count_deltas) = Self::with_backfill_pragmas(&mut db, |db| {
                let (res, _) = self.run_bookkeeping_tx(db, |tx| {
                    let unlocked = self.ocr_unlocked_snapshot();
                    let locked_folders = Self::ocr_locked_folders(tx, &unlocked)?;
                    let candidate_ids: Vec<ItemId> = live_indices
                        .iter()
                        .map(|&idx| prepared[idx].row.item_id)
                        .collect();
                    let locked_items = phoenix_db::folders::locked_item_ids_among_in_conn(
                        tx,
                        &candidate_ids,
                        &locked_folders,
                    )?;
                    let unlocked_ids: Vec<ItemId> = candidate_ids
                        .iter()
                        .copied()
                        .filter(|id| !locked_items.contains(id))
                        .collect();
                    let current_sources = Self::load_current_ocr_sources_in_tx(tx, &unlocked_ids)?;

                    let mut rows_to_upsert = Vec::with_capacity(unlocked_ids.len());
                    let mut batch_outcomes = Vec::with_capacity(live_indices.len());
                    let mut deltas: Vec<(bool, bool, bool)> =
                        Vec::with_capacity(unlocked_ids.len());
                    for &idx in &live_indices {
                        let item = &prepared[idx];
                        if locked_items.contains(&item.row.item_id) {
                            batch_outcomes.push((idx, OcrJobOutcome::Skipped));
                            continue;
                        }
                        let Some((current, prior_fresh_indexed, prior_fresh_with_text)) =
                            current_sources.get(&item.row.item_id)
                        else {
                            batch_outcomes.push((idx, OcrJobOutcome::Skipped));
                            continue;
                        };
                        if current != &item.source {
                            batch_outcomes.push((
                                idx,
                                OcrJobOutcome::FailedTransient("Item changed during OCR".into()),
                            ));
                            continue;
                        }
                        rows_to_upsert.push(item.row.clone());
                        deltas.push((
                            *prior_fresh_indexed,
                            *prior_fresh_with_text,
                            !item.row.ocr_text.is_empty(),
                        ));
                        batch_outcomes.push((
                            idx,
                            OcrJobOutcome::Indexed {
                                item_id: item.row.item_id,
                                text: item.row.ocr_text.clone(),
                            },
                        ));
                    }

                    if rows_to_upsert.is_empty() {
                        return Ok((false, (batch_outcomes, deltas)));
                    }
                    phoenix_db::ocr::upsert_item_ocr_batch(tx, &rows_to_upsert)?;
                    Ok((true, (batch_outcomes, deltas)))
                })?;
                Ok::<_, phoenix_core::PhoenixError>(res)
            })?;

            for (idx, outcome) in tx_outcomes {
                outcomes[idx] = Some(outcome);
            }

            // Initial and final pass counts are authoritative. Update progress in constant time
            // from the transaction's observed prior state so concurrent single-item OCR runs
            // cannot double-count.
            let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            for (prior_fresh_indexed, prior_fresh_with_text, now_has_text) in count_deltas {
                if !prior_fresh_indexed {
                    state.counts.indexed += 1;
                }
                if prior_fresh_with_text {
                    state.counts.with_text = state.counts.with_text.saturating_sub(1);
                }
                state.counts.with_text += u64::from(now_has_text);
            }
        }

        Ok(outcomes
            .into_iter()
            .map(|o| o.unwrap_or(OcrJobOutcome::Skipped))
            .collect())
    }

    fn process_ocr_item_on(
        &self,
        conn: &rusqlite::Connection,
        item_id: ItemId,
        engine: &dyn OcrEngine,
        force: bool,
    ) -> Result<OcrJobOutcome> {
        let unlocked = self.ocr_unlocked_snapshot();
        let locked_folders = Self::ocr_locked_folders(conn, &unlocked)?;
        match self.extract_ocr_item_on(conn, item_id, engine, force, &locked_folders)? {
            ExtractOutcome::Done(outcome) => Ok(outcome),
            ExtractOutcome::Ready(prepared) => Ok(self
                .commit_ocr_batch(&[prepared], force, None)?
                .into_iter()
                .next()
                .unwrap_or(OcrJobOutcome::Skipped)),
        }
    }

    /// Starts the non-blocking background OCR worker thread (at most one per library).
    /// No-op in Read-Only Mode, when OCR is disabled, or when no local OCR engine is installed.
    pub fn spawn_ocr_backfill(
        lib: &Arc<Self>,
        scan: bool,
        mut on_update: impl FnMut(Option<(ItemId, String)>) + Send + 'static,
    ) {
        if lib.is_read_only() {
            return;
        }
        {
            let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.enabled || state.queue.config().paused {
                return;
            }
            // Synchronize requests and shutdown under the same lock. An import arriving after
            // the final empty SELECT must get another pass, even if this worker is still alive.
            state.scan_requested |= scan;
            state.wake_requested = true;
            if state.running {
                return;
            }
            state.running = true;
        }
        let weak = Arc::downgrade(lib);
        let spawned = std::thread::Builder::new()
            .name("suzaku-ocr-backfill".into())
            .spawn(move || {
                while let Some(lib) = weak.upgrade() {
                    let should_probe = {
                        let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                        if !state.wake_requested
                            || !state.enabled
                            || state.queue.config().paused
                            || lib.is_read_only()
                        {
                            state.running = false;
                            break;
                        }
                        true
                    };
                    let _ = should_probe;
                    // Probe outside `ocr_state` mutex so `ocr_status()` on the UI thread never
                    // blocks behind a subprocess (`tesseract --list-langs`).
                    let avail = lib.refresh_ocr_environment();
                    let scan = {
                        let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                        if !state.wake_requested
                            || !state.enabled
                            || state.queue.config().paused
                            || lib.is_read_only()
                            || !avail.is_available()
                        {
                            state.running = false;
                            break;
                        }
                        state.wake_requested = false;
                        std::mem::take(&mut state.scan_requested)
                    };
                    drop(lib);
                    Self::run_ocr_backfill_loop(&weak, scan, &mut on_update);
                    if scan && let Some(lib) = weak.upgrade() {
                        let _ = lib.refresh_ocr_counts();
                    }
                }
                on_update(None);
            });
        if spawned.is_err() {
            lib.ocr_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .running = false;
        }
    }

    fn flush_pending_ocr_batch(
        lib: &Self,
        expected_gen: u64,
        pending: &mut Vec<(BackfillJob, PreparedOcrRow)>,
        pending_since: &mut Option<Instant>,
        on_update: &mut dyn FnMut(Option<(ItemId, String)>),
        writes_since_checkpoint: &mut usize,
        checkpointer: &Option<rusqlite::Connection>,
    ) -> bool {
        if pending.is_empty() {
            *pending_since = None;
            return false;
        }
        *pending_since = None;
        let batch = std::mem::take(pending);
        let (jobs, rows): (Vec<BackfillJob>, Vec<PreparedOcrRow>) = batch.into_iter().unzip();
        if lib
            .ocr_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
            != expected_gen
        {
            let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            for job in &jobs {
                state.queue.discard_in_flight(job);
            }
            return false;
        }
        let mut commit_res = lib.commit_ocr_batch(&rows, false, Some(expected_gen));
        for attempt in 0..OCR_COMMIT_RETRIES {
            if commit_res.is_ok() {
                break;
            }
            if lib
                .ocr_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .generation
                != expected_gen
            {
                let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                for job in &jobs {
                    state.queue.discard_in_flight(job);
                }
                return false;
            }
            std::thread::sleep(Duration::from_millis(50 * (attempt as u64 + 1)));
            commit_res = lib.commit_ocr_batch(&rows, false, Some(expected_gen));
        }
        match commit_res {
            Ok(outcomes) => {
                let mut updates = Vec::new();
                {
                    let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.generation != expected_gen {
                        for job in &jobs {
                            state.queue.discard_in_flight(job);
                        }
                        return false;
                    }
                    for (job, outcome) in jobs.into_iter().zip(outcomes) {
                        match outcome {
                            OcrJobOutcome::Indexed { item_id, text } => {
                                state.queue.mark_succeeded(&job);
                                updates.push((item_id, text));
                            }
                            OcrJobOutcome::Skipped => {
                                state.queue.mark_succeeded(&job);
                            }
                            OcrJobOutcome::FailedTransient(_) => {
                                state.queue.mark_failed(&job);
                            }
                            OcrJobOutcome::EngineUnavailable(_) => {
                                state.queue.mark_failed(&job);
                                state.queue.pause();
                            }
                        }
                    }
                }
                for (item_id, text) in updates {
                    *writes_since_checkpoint += 1;
                    on_update(Some((item_id, text)));
                }
                if *writes_since_checkpoint >= OCR_CHECKPOINT_EVERY {
                    *writes_since_checkpoint = 0;
                    if let Some(cp) = checkpointer {
                        let _ = cp.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                    }
                }
                false
            }
            Err(_) => {
                let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                for job in &jobs {
                    state.queue.mark_failed(job);
                }
                true
            }
        }
    }

    fn run_ocr_backfill_loop(
        weak: &Weak<Self>,
        scan: bool,
        on_update: &mut dyn FnMut(Option<(ItemId, String)>),
    ) {
        let Some(first_lib) = weak.upgrade() else {
            return;
        };
        let Ok(read_conn) = open_read_only(&first_lib.db_path) else {
            return;
        };
        let checkpointer = rusqlite::Connection::open(&first_lib.db_path)
            .ok()
            .and_then(|c| {
                c.execute_batch("PRAGMA busy_timeout = 250;").ok()?;
                Some(c)
            });
        if scan {
            let _ = first_lib.refresh_ocr_counts();
        }
        let loop_gen = first_lib
            .ocr_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        drop(first_lib);

        // Each new scan includes lower IDs invalidated by Eagle or a folder unlock.
        let mut cursor = -1;
        let mut writes_since_checkpoint = 0usize;
        let mut pending: Vec<(BackfillJob, PreparedOcrRow)> = Vec::with_capacity(OCR_COMMIT_BATCH);
        let mut pending_since: Option<Instant> = None;
        let mut cached_lock_state: Option<(HashSet<FolderId>, Vec<FolderId>)> = None;
        loop {
            let Some(lib) = weak.upgrade() else {
                break;
            };
            if lib.is_read_only() {
                Self::flush_pending_ocr_batch(
                    &lib,
                    loop_gen,
                    &mut pending,
                    &mut pending_since,
                    on_update,
                    &mut writes_since_checkpoint,
                    &checkpointer,
                );
                break;
            }
            let (enabled, paused, queue_empty, flush_requested, current_gen) = {
                let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    state.enabled,
                    state.queue.config().paused,
                    state.queue.is_empty(),
                    std::mem::take(&mut state.flush_requested),
                    state.generation,
                )
            };
            if current_gen != loop_gen {
                Self::flush_pending_ocr_batch(
                    &lib,
                    loop_gen,
                    &mut pending,
                    &mut pending_since,
                    on_update,
                    &mut writes_since_checkpoint,
                    &checkpointer,
                );
                break;
            }
            if !enabled || paused {
                Self::flush_pending_ocr_batch(
                    &lib,
                    loop_gen,
                    &mut pending,
                    &mut pending_since,
                    on_update,
                    &mut writes_since_checkpoint,
                    &checkpointer,
                );
                break;
            }
            if !pending.is_empty()
                && (flush_requested
                    || pending_since.is_some_and(|t| t.elapsed() >= OCR_COMMIT_MAX_AGE))
            {
                let had_commit_err = Self::flush_pending_ocr_batch(
                    &lib,
                    loop_gen,
                    &mut pending,
                    &mut pending_since,
                    on_update,
                    &mut writes_since_checkpoint,
                    &checkpointer,
                );
                if had_commit_err {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            if queue_empty {
                let seeded = if scan {
                    matches!(
                        lib.seed_ocr_background_batch(&read_conn, &mut cursor, OCR_SEED_BATCH),
                        Ok(n) if n > 0
                    )
                } else {
                    false
                };
                if !seeded {
                    let had_commit_err = Self::flush_pending_ocr_batch(
                        &lib,
                        loop_gen,
                        &mut pending,
                        &mut pending_since,
                        on_update,
                        &mut writes_since_checkpoint,
                        &checkpointer,
                    );
                    let still_empty = lib
                        .ocr_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .queue
                        .is_empty();
                    if still_empty {
                        break;
                    }
                    if had_commit_err {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    continue;
                }
            }

            let (job, engine) = {
                let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                if !state.enabled || state.queue.config().paused || state.generation != loop_gen {
                    continue;
                }
                let Some(job) = state.queue.claim_batch(1, true).into_iter().next() else {
                    drop(state);
                    Self::flush_pending_ocr_batch(
                        &lib,
                        loop_gen,
                        &mut pending,
                        &mut pending_since,
                        on_update,
                        &mut writes_since_checkpoint,
                        &checkpointer,
                    );
                    break;
                };
                (job, Arc::clone(&state.engine))
            };

            let current_unlocked = lib.ocr_unlocked_snapshot();
            let needs_lock_refresh = pending.is_empty()
                || cached_lock_state
                    .as_ref()
                    .is_none_or(|(unlocked, _)| unlocked != &current_unlocked);
            if needs_lock_refresh {
                match Self::ocr_locked_folders(&read_conn, &current_unlocked) {
                    Ok(locked) => cached_lock_state = Some((current_unlocked, locked)),
                    Err(_) => {
                        lib.ocr_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .queue
                            .mark_failed(&job);
                        Self::flush_pending_ocr_batch(
                            &lib,
                            loop_gen,
                            &mut pending,
                            &mut pending_since,
                            on_update,
                            &mut writes_since_checkpoint,
                            &checkpointer,
                        );
                        break;
                    }
                }
            }
            let locked_folders = cached_lock_state
                .as_ref()
                .map(|(_, locked)| locked.as_slice())
                .unwrap_or(&[]);

            let extract = lib
                .extract_ocr_item_on(
                    &read_conn,
                    job.item_id,
                    engine.as_ref(),
                    false,
                    locked_folders,
                )
                .unwrap_or_else(|err| {
                    ExtractOutcome::Done(OcrJobOutcome::FailedTransient(err.to_string()))
                });

            match extract {
                ExtractOutcome::Ready(prepared) => {
                    if pending.is_empty() {
                        pending_since = Some(Instant::now());
                    }
                    let flush_flagged = std::mem::take(
                        &mut lib
                            .ocr_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .flush_requested,
                    );
                    let flush_now = job.priority == BackfillPriority::ViewportNow
                        || flush_flagged
                        || pending.len() + 1 >= OCR_COMMIT_BATCH
                        || pending_since.is_some_and(|t| t.elapsed() >= OCR_COMMIT_MAX_AGE);
                    pending.push((job, prepared));
                    if flush_now {
                        let had_commit_err = Self::flush_pending_ocr_batch(
                            &lib,
                            loop_gen,
                            &mut pending,
                            &mut pending_since,
                            on_update,
                            &mut writes_since_checkpoint,
                            &checkpointer,
                        );
                        if had_commit_err {
                            std::thread::sleep(Duration::from_millis(100));
                            continue;
                        }
                    }
                    std::thread::sleep(OCR_STEP_PAUSE);
                }
                ExtractOutcome::Done(OcrJobOutcome::Skipped)
                | ExtractOutcome::Done(OcrJobOutcome::Indexed { .. }) => {
                    lib.ocr_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .queue
                        .mark_succeeded(&job);
                }
                ExtractOutcome::Done(OcrJobOutcome::FailedTransient(_)) => {
                    lib.ocr_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .queue
                        .mark_failed(&job);
                    std::thread::sleep(Duration::from_millis(100));
                }
                ExtractOutcome::Done(OcrJobOutcome::EngineUnavailable(_)) => {
                    Self::flush_pending_ocr_batch(
                        &lib,
                        loop_gen,
                        &mut pending,
                        &mut pending_since,
                        on_update,
                        &mut writes_since_checkpoint,
                        &checkpointer,
                    );
                    let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                    state.queue.mark_failed(&job);
                    state.queue.pause();
                    break;
                }
            }
        }
    }

    /// Helper for checking whether an item kind is eligible for OCR UI display.
    pub fn is_ocr_eligible_item(kind: MediaKind, ext: &str) -> bool {
        kind == MediaKind::Image && phoenix_db::ocr::is_ocr_capable_ext(ext)
    }

    #[cfg(test)]
    pub(crate) fn item_ocr_for_test(&self, item_id: ItemId) -> Option<ItemOcrRow> {
        let conn = open_read_only(&self.db_path).ok()?;
        phoenix_db::ocr::get_item_ocr(&conn, item_id).ok()?
    }
}

/// Helper to create a shared default [`OcrBackfillState`] inside [`LiveLibrary`].
pub(crate) fn new_ocr_state() -> Mutex<OcrBackfillState> {
    Mutex::new(OcrBackfillState::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{FastCatalog, LiveQuery};
    use phoenix_ai::ocr::OcrAvailability;
    use phoenix_core::{ContentRating, EagleId, Filter, Item, SortDir, SortKey};
    use phoenix_db::PhoenixDb;
    use phoenix_db::items::ItemRepository;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type DuringExtraction = Box<dyn Fn(&Path) + Send + Sync>;

    struct MockOcrEngine {
        during_extraction: Option<DuringExtraction>,
        responses: Mutex<HashMap<String, std::result::Result<String, OcrError>>>,
        calls: AtomicUsize,
    }

    impl MockOcrEngine {
        fn new(entries: Vec<(&str, std::result::Result<&str, OcrError>)>) -> Self {
            let map = entries
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.map(ToString::to_string)))
                .collect();
            Self {
                during_extraction: None,
                responses: Mutex::new(map),
                calls: AtomicUsize::new(0),
            }
        }

        fn set(&self, file_name: &str, result: std::result::Result<&str, OcrError>) {
            self.responses
                .lock()
                .unwrap()
                .insert(file_name.to_string(), result.map(ToString::to_string));
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl OcrEngine for MockOcrEngine {
        fn engine_id(&self) -> &'static str {
            "mock-ocr"
        }

        fn availability(&self) -> OcrAvailability {
            OcrAvailability::Available {
                engine_id: "mock-ocr".to_string(),
                label: "Mock OCR (Latin + CJK)".to_string(),
            }
        }

        fn extract_text(&self, path: &std::path::Path) -> std::result::Result<String, OcrError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(hook) = &self.during_extraction {
                hook(path);
            }
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            match self.responses.lock().unwrap().get(name) {
                Some(Ok(text)) => Ok(text.clone()),
                Some(Err(OcrError::Transient(m))) => Err(OcrError::Transient(m.clone())),
                Some(Err(OcrError::Unsupported(m))) => Err(OcrError::Unsupported(m.clone())),
                Some(Err(OcrError::Unavailable(m))) => Err(OcrError::Unavailable(m.clone())),
                None => Ok(String::new()),
            }
        }
    }

    fn make_ocr_fixture(tag: &str, specs: &[(u32, &str, &str, &[u8])]) -> (LiveLibrary, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-ocr-test-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let eagle_root = dir.join("Ocr.library");
        std::fs::create_dir_all(eagle_root.join("images")).expect("images dir");
        let db_path = dir.join("phoenix.db");
        {
            let mut db = PhoenixDb::open(&db_path).expect("open db");
            db.conn()
                .execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [eagle_root.to_string_lossy().as_ref()],
                )
                .expect("library_root");
            let mut items = Vec::new();
            for &(id, name, ext, bytes) in specs {
                let eagle_id = format!("OCRTEST{id:05}");
                let info = eagle_root.join("images").join(format!("{eagle_id}.info"));
                std::fs::create_dir_all(&info).expect("info dir");
                std::fs::write(info.join(format!("{name}.{ext}")), bytes).expect("write image");
                items.push(Item {
                    id: ItemId(id),
                    eagle_id: EagleId(eagle_id),
                    name: name.to_string(),
                    ext: ext.to_string(),
                    kind: MediaKind::Image,
                    size_bytes: bytes.len() as u64,
                    width: 800,
                    height: 600,
                    duration_ms: None,
                    created_at_ms: i64::from(id) * 1000,
                    modified_at_ms: i64::from(id) * 1000,
                    rating: 0,
                    content_rating: ContentRating::Unrated,
                    favourite: false,
                    seen: false,
                    trashed_at_ms: None,
                    annotation: None,
                    url: None,
                    blake3_hash: None,
                    phash: None,
                    thumbhash: None,
                    folders: Vec::new(),
                    tags: Vec::new(),
                    palettes: Vec::new(),
                    eagle_extra_json: None,
                });
            }
            db.upsert_items_batch(&items).expect("upsert items");
        }
        let lib = LiveLibrary::open(&db_path).expect("open LiveLibrary");
        (lib, dir)
    }

    #[test]
    fn priority_scheduling_negative_markers_retries_and_file_invalidation() {
        let (lib, dir) = make_ocr_fixture(
            "priority-invalid",
            &[
                (1, "poster", "png", b"img1-v1"),
                (2, "blank", "jpg", b"img2-v1"),
                (3, "flaky", "png", b"img3-v1"),
            ],
        );
        let engine = Arc::new(MockOcrEngine::new(vec![
            ("poster.png", Ok("Tokyo Station Exit 4B")),
            ("blank.jpg", Ok("   \n\t  ")),
            ("flaky.png", Err(OcrError::Transient("busy".into()))),
        ]));
        lib.set_ocr_engine_for_test(engine.clone());

        // Enqueue in reverse priority order: BackgroundIdle, CurrentFolder, ViewportNow.
        lib.enqueue_ocr_items(&[ItemId(3)], BackfillPriority::BackgroundIdle);
        lib.enqueue_ocr_items(&[ItemId(2)], BackfillPriority::CurrentFolder);
        lib.enqueue_ocr_items(&[ItemId(1)], BackfillPriority::ViewportNow);

        let conn = open_read_only(&lib.db_path).expect("ro conn");

        // 1. ViewportNow runs first.
        let (job1, out1) = lib.run_next_ocr_job_on(&conn, true).expect("job1").unwrap();
        assert_eq!(job1.item_id, ItemId(1));
        assert!(matches!(out1, OcrJobOutcome::Indexed { .. }));
        let row1 = lib.item_ocr_for_test(ItemId(1)).expect("row1");
        assert_eq!(row1.ocr_text, "Tokyo Station Exit 4B");

        // 2. CurrentFolder runs second and stores a negative marker for textless image.
        let (job2, out2) = lib.run_next_ocr_job_on(&conn, true).expect("job2").unwrap();
        assert_eq!(job2.item_id, ItemId(2));
        assert!(matches!(out2, OcrJobOutcome::Indexed { .. }));
        let row2 = lib.item_ocr_for_test(ItemId(2)).expect("row2");
        assert_eq!(row2.ocr_text, "");

        // Re-running blank.jpg without file change skips OCR (does not call engine again).
        let calls_before = engine.call_count();
        let skip_out = lib.run_ocr_for_item_now(ItemId(2), false).expect("skip");
        assert!(matches!(skip_out, OcrJobOutcome::Skipped));
        assert_eq!(engine.call_count(), calls_before);

        // 3. BackgroundIdle flaky job retries up to cap and dead-letters cleanly.
        for _ in 0..4 {
            let Some((job, outcome)) = lib.run_next_ocr_job_on(&conn, true).expect("retry") else {
                break;
            };
            assert_eq!(job.item_id, ItemId(3));
            assert!(matches!(outcome, OcrJobOutcome::FailedTransient(_)));
        }
        assert!(
            lib.run_next_ocr_job_on(&conn, true)
                .expect("done")
                .is_none()
        );
        assert_eq!(lib.ocr_status().failed, 1);

        // 4. Modifying poster.png on disk invalidates stale OCR and re-extracts updated text.
        let poster_path = dir
            .join("Ocr.library")
            .join("images")
            .join("OCRTEST00001.info")
            .join("poster.png");
        std::fs::write(&poster_path, b"img1-v2-updated-bytes").expect("rewrite poster");
        engine.set("poster.png", Ok("Shibuya Crossing 2026"));

        assert!(
            lib.queue_selected_ocr_if_stale(ItemId(1), &poster_path)
                .expect("invalidate")
        );
        let (_, rerun) = lib
            .run_next_ocr_job_on(&conn, true)
            .expect("rerun")
            .unwrap();
        assert!(matches!(rerun, OcrJobOutcome::Indexed { .. }));
        let updated = lib.item_ocr_for_test(ItemId(1)).expect("updated row");
        assert_eq!(updated.ocr_text, "Shibuya Crossing 2026");

        // 5. Read-Only Mode blocks background writes and manual re-run.
        lib.set_read_only_mode(true);
        let ro_out = lib.run_ocr_for_item_now(ItemId(1), true).expect("ro");
        assert!(matches!(ro_out, OcrJobOutcome::Skipped));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_database_write_releases_the_only_worker_slot() {
        let (lib, dir) = make_ocr_fixture("db-errors", &[(1, "page", "png", b"a")]);
        lib.set_ocr_engine_for_test(Arc::new(MockOcrEngine::new(vec![])));
        let conn = open_read_only(&lib.db_path).unwrap();
        lib.exec_sql_for_test(
            "CREATE TRIGGER fail_ocr BEFORE INSERT ON item_ocr
             BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
        );
        lib.enqueue_ocr_items(&[ItemId(1)], BackfillPriority::ViewportNow);
        let (_, outcome) = lib.run_next_ocr_job_on(&conn, true).unwrap().unwrap();
        assert!(matches!(outcome, OcrJobOutcome::FailedTransient(_)));
        assert_eq!(lib.ocr_status().in_flight, 0);
        assert_eq!(lib.ocr_status().pending, 1);
        lib.exec_sql_for_test("DROP TRIGGER fail_ocr");
        let (_, outcome) = lib.run_next_ocr_job_on(&conn, true).unwrap().unwrap();
        assert!(matches!(outcome, OcrJobOutcome::Indexed { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_ancestors_block_queued_and_manual_ocr_even_if_relocked_during_extraction() {
        let (lib, dir) = make_ocr_fixture("relock", &[(1, "page", "png", b"a")]);
        let lib = Arc::new(lib);
        let conn = open_read_only(&lib.db_path).unwrap();
        lib.exec_sql_for_test(
            r#"INSERT INTO folders (id, name, eagle_extra_json) VALUES (99, 'Vault', '{"password":"hash"}');
               INSERT INTO folders (id, name, parent_id) VALUES (100, 'Child', 99);
               INSERT INTO item_folders (item_id, folder_id) VALUES (1, 100);"#,
        );
        let weak = Arc::downgrade(&lib);
        let mut mock = MockOcrEngine::new(vec![("page.png", Ok("private text"))]);
        mock.during_extraction = Some(Box::new(move |_| {
            weak.upgrade()
                .unwrap()
                .set_exif_unlocked_folders(&Default::default());
        }));
        let engine = Arc::new(mock);
        lib.set_ocr_engine_for_test(engine.clone());
        let grant = std::collections::HashSet::from([FolderId(99)]);
        lib.set_exif_unlocked_folders(&grant);
        let mut cursor = -1;
        assert_eq!(
            lib.seed_ocr_background_batch(&conn, &mut cursor, 1)
                .unwrap(),
            1
        );
        lib.set_exif_unlocked_folders(&Default::default());
        let (_, outcome) = lib.run_next_ocr_job_on(&conn, true).unwrap().unwrap();
        assert_eq!(outcome, OcrJobOutcome::Skipped);
        assert_eq!(
            lib.run_ocr_for_item_now(ItemId(1), true).unwrap(),
            OcrJobOutcome::Skipped
        );
        assert_eq!(engine.call_count(), 0);
        lib.set_exif_unlocked_folders(&grant);
        assert_eq!(
            lib.run_ocr_for_item_now(ItemId(1), true).unwrap(),
            OcrJobOutcome::Skipped
        );
        assert_eq!(engine.call_count(), 1);
        assert!(lib.item_ocr_for_test(ItemId(1)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replaced_image_cannot_receive_the_previous_files_ocr() {
        let (lib, dir) = make_ocr_fixture("replaced", &[(1, "page", "png", b"a")]);
        let mut mock = MockOcrEngine::new(vec![("page.png", Ok("old text"))]);
        mock.during_extraction = Some(Box::new(|path| {
            std::fs::write(path, b"new contents").unwrap()
        }));
        lib.set_ocr_engine_for_test(Arc::new(mock));
        let outcome = lib.run_ocr_for_item_now(ItemId(1), true).unwrap();
        assert!(matches!(outcome, OcrJobOutcome::FailedTransient(_)));
        assert!(lib.item_ocr_for_test(ItemId(1)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn another_scan_after_drain_picks_up_lower_ids_and_new_items() {
        let (lib, dir) = make_ocr_fixture(
            "rescan",
            &[(1, "first", "png", b"a"), (2, "second", "png", b"b")],
        );
        let lib = Arc::new(lib);
        let mock = Arc::new(MockOcrEngine::new(vec![]));
        lib.set_ocr_engine_for_test(mock.clone());
        let scan = || {
            let (tx, rx) = std::sync::mpsc::channel();
            LiveLibrary::spawn_ocr_backfill(&lib, true, move |update| {
                if update.is_none() {
                    tx.send(()).unwrap();
                }
            });
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(!lib.ocr_status().running);
        };
        lib.exec_sql_for_test("UPDATE items SET trashed_at_ms = 100 WHERE id = 2");
        scan();
        assert_eq!(mock.call_count(), 1);
        lib.exec_sql_for_test(
            "DELETE FROM item_ocr WHERE item_id = 1;
                               UPDATE items SET trashed_at_ms = NULL WHERE id = 2;",
        );
        scan();
        assert_eq!(mock.call_count(), 3);
        assert_eq!(lib.ocr_status().indexed, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_search_scope_filters_and_isolates_ocr_matches_in_catalog_and_sql() {
        use crate::filters::{ExtraQuery, ScopeField, SearchScope};

        let (lib, dir) = make_ocr_fixture(
            "search-scope",
            &[
                (1, "receipt_scan", "png", b"a"),
                (2, "invoice_note", "png", b"b"),
            ],
        );
        let engine = Arc::new(MockOcrEngine::new(vec![
            ("receipt_scan.png", Ok("Total Due: 4092 AI")),
            ("invoice_note.png", Ok("")),
        ]));
        lib.set_ocr_engine_for_test(engine);
        assert!(matches!(
            lib.run_ocr_for_item_now(ItemId(1), false).expect("ocr 1"),
            OcrJobOutcome::Indexed { .. }
        ));
        assert!(matches!(
            lib.run_ocr_for_item_now(ItemId(2), false).expect("ocr 2"),
            OcrJobOutcome::Indexed { .. }
        ));

        let run_query = |q: &str, scope: SearchScope| -> Vec<ItemId> {
            let live_q = LiveQuery {
                folder: None,
                search: q.to_string(),
                filter: Filter::default(),
                include_subfolders: true,
                orientation: None,
                color: None,
                untagged_only: false,
                unsorted_only: false,
                trash_view: false,
                sort_key: SortKey::default(),
                sort_dir: SortDir::Desc,
                extra: ExtraQuery {
                    scope,
                    ..ExtraQuery::default()
                },
            };
            let snap = lib.query_snapshot(&live_q, None).expect("query");
            snap.ids.into_iter().map(ItemId).collect()
        };

        let verify_both_paths = |label: &str| {
            // Default scope includes OCR matches for >=3 char and <3 char queries.
            assert_eq!(
                run_query("4092", SearchScope::default()),
                vec![ItemId(1)],
                "{label}: >=3 char OCR match"
            );
            assert_eq!(
                run_query("AI", SearchScope::default()),
                vec![ItemId(1)],
                "{label}: <3 char OCR match"
            );

            assert_eq!(
                run_query("in", SearchScope::default()),
                vec![ItemId(2)],
                "{label}: short name hits remain visible alongside OCR"
            );
            // Disabling ocr_text excludes OCR-only matches.
            let no_ocr = SearchScope {
                ocr_text: false,
                ..SearchScope::default()
            };
            assert!(
                run_query("4092", no_ocr).is_empty(),
                "{label}: disabled ocr_text excludes >=3 char match"
            );
            assert!(
                run_query("AI", no_ocr).is_empty(),
                "{label}: disabled ocr_text excludes <3 char match"
            );

            // Selecting ONLY Image text (OCR) isolates OCR matches and excludes name-only hits.
            let mut only_ocr = SearchScope {
                name: false,
                folder_name: false,
                folder_description: false,
                extension: false,
                tags: false,
                notes: false,
                url: false,
                ocr_text: true,
                visual_meaning: false,
            };
            assert!(only_ocr.get(ScopeField::OcrText));
            assert_eq!(
                run_query("4092", only_ocr),
                vec![ItemId(1)],
                "{label}: OCR-only finds OCR text"
            );
            assert!(
                run_query("invoice_note", only_ocr).is_empty(),
                "{label}: OCR-only does not match filename"
            );
            only_ocr.toggle(ScopeField::OcrText); // cannot turn off the last field
            assert!(only_ocr.ocr_text);
        };

        // 1. SQL fallback path (no warm catalog installed yet).
        verify_both_paths("sql");

        // 2. Warm FastCatalog path.
        let conn = open_read_only(&lib.db_path).expect("conn");
        let cat = FastCatalog::build_from_conn(&conn).expect("catalog");
        lib.install_fresh_catalog_for_test(cat);
        verify_both_paths("fast_catalog");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_backfill_batches_commits_keeps_fts_compact_and_counts_accurate() {
        let total = 35u32;
        let names: Vec<String> = (1..=total).map(|i| format!("frame_{i:02}")).collect();
        let specs: Vec<(u32, &str, &str, &[u8])> = names
            .iter()
            .enumerate()
            .map(|(idx, name)| {
                (
                    (idx + 1) as u32,
                    name.as_str(),
                    "png",
                    b"img-bytes".as_slice(),
                )
            })
            .collect();
        let (lib, dir) = make_ocr_fixture("batched-bulk", &specs);
        let lib = Arc::new(lib);

        // 7 positive images, 28 negative (textless) images.
        let mut entries = Vec::new();
        for i in 1..=total {
            if i % 5 == 0 {
                entries.push((
                    format!("frame_{i:02}.png"),
                    Ok(format!("Banner text {i} AI")),
                ));
            } else {
                entries.push((format!("frame_{i:02}.png"), Ok(String::new())));
            }
        }
        let mock = Arc::new(MockOcrEngine {
            during_extraction: None,
            responses: Mutex::new(entries.into_iter().collect()),
            calls: AtomicUsize::new(0),
        });
        lib.set_ocr_engine_for_test(mock.clone());

        let commits_before = lib.bookkeeping_commits.load(Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel();
        LiveLibrary::spawn_ocr_backfill(&lib, true, move |update| {
            if update.is_none() {
                let _ = tx.send(());
            }
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("backfill finish");

        let commits_used = lib.bookkeeping_commits.load(Ordering::SeqCst) - commits_before;
        let expected_batches = (total as u64).div_ceil(OCR_COMMIT_BATCH as u64);
        assert_eq!(
            commits_used, expected_batches,
            "expected {expected_batches} batched writer commits for {total} items, got {commits_used}"
        );
        assert_eq!(mock.call_count(), total as usize);

        let status = lib.ocr_status();
        assert_eq!(status.total_eligible, u64::from(total));
        assert_eq!(status.indexed, u64::from(total));
        assert_eq!(status.with_text, 7);
        assert_eq!(status.in_flight, 0);
        assert_eq!(status.pending, 0);

        // Verify FTS5 docsize only stores the 7 text-bearing rows (zero textless bloat).
        let conn = open_read_only(&lib.db_path).expect("ro conn");
        let docsize: i64 = conn
            .query_row("SELECT COUNT(*) FROM item_ocr_fts_docsize", [], |r| {
                r.get(0)
            })
            .expect("docsize");
        assert_eq!(docsize, 7);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batched_commit_isolates_relocked_and_stale_items_without_dropping_valid_rows() {
        let (lib, dir) = make_ocr_fixture(
            "batch-safety",
            &[
                (1, "clean_a", "png", b"a"),
                (2, "vault_b", "png", b"b"),
                (3, "replaced_c", "png", b"c"),
                (4, "clean_d", "png", b"d"),
            ],
        );
        let lib = Arc::new(lib);
        lib.exec_sql_for_test(
            r#"INSERT INTO folders (id, name, eagle_extra_json) VALUES (50, 'Secret', '{"password":"hash"}');
               INSERT INTO folders (id, name, parent_id) VALUES (51, 'Nested', 50);
               INSERT INTO item_folders (item_id, folder_id) VALUES (2, 51);"#,
        );
        let grant = HashSet::from([FolderId(50)]);
        lib.set_exif_unlocked_folders(&grant);

        let replaced_path = dir
            .join("Ocr.library")
            .join("images")
            .join("OCRTEST00003.info")
            .join("replaced_c.png");
        let weak = Arc::downgrade(&lib);
        let replaced_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let replaced_once_hook = Arc::clone(&replaced_once);
        let replaced_path_hook = replaced_path.clone();

        let mut mock = MockOcrEngine::new(vec![
            ("clean_a.png", Ok("Clean alpha")),
            ("vault_b.png", Ok("Private vault text")),
            ("replaced_c.png", Ok("Stale old text")),
            ("clean_d.png", Ok("")),
        ]);
        mock.during_extraction = Some(Box::new(move |path| {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if name == "vault_b.png" {
                // Relock folder 50 while vault_b is being extracted.
                weak.upgrade()
                    .unwrap()
                    .set_exif_unlocked_folders(&HashSet::new());
            } else if name == "replaced_c.png" && !replaced_once_hook.swap(true, Ordering::SeqCst) {
                // Overwrite replaced_c.png on disk during its first extraction.
                std::fs::write(&replaced_path_hook, b"c-updated-bytes").expect("overwrite");
            }
        }));
        let mock = Arc::new(mock);
        lib.set_ocr_engine_for_test(mock.clone());

        // Enqueue all 4 in one background pass (all < OCR_COMMIT_BATCH, flushed together).
        lib.enqueue_ocr_items(
            &[ItemId(1), ItemId(2), ItemId(3), ItemId(4)],
            BackfillPriority::BackgroundIdle,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        LiveLibrary::spawn_ocr_backfill(&lib, false, move |update| {
            if update.is_none() {
                let _ = tx.send(());
            }
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("backfill finish");

        // Clean items 1 & 4 persisted.
        assert_eq!(
            lib.item_ocr_for_test(ItemId(1)).expect("item 1").ocr_text,
            "Clean alpha"
        );
        assert_eq!(
            lib.item_ocr_for_test(ItemId(4)).expect("item 4").ocr_text,
            ""
        );
        // Relocked item 2 was NEVER persisted.
        assert!(lib.item_ocr_for_test(ItemId(2)).is_none());
        // Item 3 failed transiently on its stale first attempt, was re-queued, and succeeded on
        // retry with the updated file metadata (file_size == "c-updated-bytes".len()).
        let row3 = lib.item_ocr_for_test(ItemId(3)).expect("item 3 retried");
        assert_eq!(row3.file_size, b"c-updated-bytes".len() as u64);

        let counts = lib.refresh_ocr_counts().expect("counts");
        assert_eq!(
            counts,
            OcrProgressCounts {
                total_eligible: 4,
                indexed: 3,
                with_text: 2,
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn viewport_now_priority_flushes_immediately_without_waiting_for_full_batch() {
        let (lib, dir) = make_ocr_fixture(
            "viewport-flush",
            &[
                (1, "bg_1", "png", b"a"),
                (2, "vp_2", "png", b"b"),
                (3, "bg_3", "png", b"c"),
            ],
        );
        let lib = Arc::new(lib);
        let mock = Arc::new(MockOcrEngine::new(vec![
            ("bg_1.png", Ok("bg one")),
            ("vp_2.png", Ok("viewport two")),
            ("bg_3.png", Ok("bg three")),
        ]));
        lib.set_ocr_engine_for_test(mock);

        lib.enqueue_ocr_items(&[ItemId(1), ItemId(3)], BackfillPriority::BackgroundIdle);
        lib.enqueue_ocr_items(&[ItemId(2)], BackfillPriority::ViewportNow);

        let (tx, rx) = std::sync::mpsc::channel();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_cb = Arc::clone(&observed);
        LiveLibrary::spawn_ocr_backfill(&lib, false, move |update| match update {
            Some((id, text)) => observed_cb.lock().unwrap().push((id, text)),
            None => {
                let _ = tx.send(());
            }
        });
        rx.recv_timeout(Duration::from_secs(10)).expect("finish");

        // ViewportNow item 2 must be committed and delivered FIRST (flushed immediately),
        // followed by the remaining background batch (items 1 and 3) in a second commit.
        let updates = observed.lock().unwrap();
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0].0, ItemId(2));
        assert_eq!(lib.bookkeeping_commits.load(Ordering::SeqCst), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn viewport_now_request_for_buffered_item_flushes_and_metadata_edit_does_not_discard() {
        let (lib, dir) = make_ocr_fixture(
            "viewport-buffered-flush",
            &[
                (1, "item_1", "png", b"a"),
                (2, "item_2", "png", b"b"),
                (3, "item_3", "png", b"c"),
            ],
        );
        let lib = Arc::new(lib);
        let weak = Arc::downgrade(&lib);
        let mut mock = MockOcrEngine::new(vec![
            ("item_1.png", Ok("first buffered text")),
            ("item_2.png", Ok("second text")),
            ("item_3.png", Ok("third text")),
        ]);
        mock.during_extraction = Some(Box::new(move |path| {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if name == "item_2.png" {
                let lib = weak.upgrade().unwrap();
                // 1) Selecting already-buffered item 1 at ViewportNow must trigger an early flush.
                lib.enqueue_ocr_items(&[ItemId(1)], BackfillPriority::ViewportNow);
                // 2) Metadata-only modified_at_ms bump on buffered item 1 must NOT discard its OCR.
                lib.exec_sql_for_test(
                    "UPDATE items SET modified_at_ms = modified_at_ms + 5000 WHERE id = 1;",
                );
            }
        }));
        lib.set_ocr_engine_for_test(Arc::new(mock));

        lib.enqueue_ocr_items(
            &[ItemId(1), ItemId(2), ItemId(3)],
            BackfillPriority::BackgroundIdle,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        LiveLibrary::spawn_ocr_backfill(&lib, false, move |update| {
            if update.is_none() {
                let _ = tx.send(());
            }
        });
        rx.recv_timeout(Duration::from_secs(10)).expect("finish");

        // Item 1 was preserved despite modified_at_ms bump, and the ViewportNow request on
        // buffered item 1 flushed early so total commits = 2 (flush after item 2 + final item 3).
        assert_eq!(
            lib.item_ocr_for_test(ItemId(1)).expect("item 1").ocr_text,
            "first buffered text"
        );
        assert_eq!(
            lib.bookkeeping_commits.load(Ordering::SeqCst),
            2,
            "ViewportNow on buffered item 1 should flush before the final batch"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_failed_ocr_requeues_dead_letter_jobs_and_honours_read_only() {
        let (lib, dir) = make_ocr_fixture("retry-failed", &[(1, "flaky", "png", b"data")]);
        let flaky = Arc::new(MockOcrEngine::new(vec![(
            "flaky.png",
            Err(OcrError::Transient("busy".into())),
        )]));
        lib.set_ocr_engine_for_test(flaky);
        lib.enqueue_ocr_items(&[ItemId(1)], BackfillPriority::BackgroundIdle);

        let conn = open_read_only(&lib.db_path).expect("ro");
        for _ in 0..3 {
            let _ = lib.run_next_ocr_job_on(&conn, true).expect("run");
        }
        assert_eq!(lib.ocr_status().failed, 1);
        assert_eq!(lib.ocr_status().pending, 0);

        // Read-Only Mode refuses to retry.
        lib.set_read_only_mode(true);
        assert_eq!(lib.retry_failed_ocr(), 0);
        assert_eq!(lib.ocr_status().failed, 1);
        lib.set_read_only_mode(false);

        // Once the source is readable again, Retry failed re-queues and resets failed to 0.
        lib.set_ocr_engine_for_test(Arc::new(MockOcrEngine::new(vec![(
            "flaky.png",
            Ok("Recovered text"),
        )])));
        assert_eq!(lib.retry_failed_ocr(), 1);
        assert_eq!(lib.ocr_status().failed, 0);
        assert_eq!(lib.ocr_status().pending, 1);

        let (_, outcome) = lib
            .run_next_ocr_job_on(&conn, true)
            .expect("retry run")
            .expect("job");
        assert!(matches!(outcome, OcrJobOutcome::Indexed { .. }));
        assert_eq!(
            lib.item_ocr_for_test(ItemId(1)).expect("row").ocr_text,
            "Recovered text"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reindex_ocr_clears_rows_resets_counts_and_honours_read_only() {
        let (lib, dir) = make_ocr_fixture(
            "reindex-ocr",
            &[(1, "first", "png", b"a"), (2, "second", "png", b"b")],
        );
        lib.set_ocr_engine_for_test(Arc::new(MockOcrEngine::new(vec![
            ("first.png", Ok("Alpha")),
            ("second.png", Ok("Beta")),
        ])));
        lib.run_ocr_for_item_now(ItemId(1), true).expect("ocr 1");
        lib.run_ocr_for_item_now(ItemId(2), true).expect("ocr 2");
        lib.refresh_ocr_counts().expect("counts");
        assert_eq!(lib.ocr_status().indexed, 2);
        assert_eq!(lib.ocr_status().with_text, 2);

        // Read-Only Mode performs zero writes.
        lib.set_read_only_mode(true);
        assert_eq!(lib.reindex_ocr().expect("ro reindex"), 0);
        assert!(lib.item_ocr_for_test(ItemId(1)).is_some());
        lib.set_read_only_mode(false);

        // Writable re-index clears all rows and resets progress counts.
        let cleared = lib.reindex_ocr().expect("reindex");
        assert_eq!(cleared, 2);
        assert!(lib.item_ocr_for_test(ItemId(1)).is_none());
        assert!(lib.item_ocr_for_test(ItemId(2)).is_none());
        let status = lib.ocr_status();
        assert_eq!(status.total_eligible, 2);
        assert_eq!(status.indexed, 0);
        assert_eq!(status.with_text, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reindex_race_never_leaves_stale_rows_from_blocked_worker() {
        for round in 0..20 {
            let (lib, dir) =
                make_ocr_fixture(&format!("reindex-race-{round}"), &[(1, "one", "png", b"a")]);
            let lib = Arc::new(lib);
            let engine: Arc<dyn OcrEngine> =
                Arc::new(MockOcrEngine::new(vec![("one.png", Ok("OLD"))]));
            lib.set_ocr_engine_for_test(Arc::clone(&engine));
            lib.enqueue_ocr_items(&[ItemId(1)], BackfillPriority::BackgroundIdle);
            let job = lib
                .ocr_state
                .lock()
                .unwrap()
                .queue
                .claim_batch(1, true)
                .remove(0);
            let conn = open_read_only(&lib.db_path).unwrap();
            let ExtractOutcome::Ready(row) = lib
                .extract_ocr_item_on(&conn, ItemId(1), engine.as_ref(), false, &[])
                .unwrap()
            else {
                panic!("expected ready OCR row")
            };
            let loop_gen = lib.ocr_state.lock().unwrap().generation;
            // Hold the writer lock while both reindex and worker commit arrive.
            let writer = lib.lock_writer_ready().unwrap();
            let (a, b) = (Arc::clone(&lib), Arc::clone(&lib));
            let ui = std::thread::spawn(move || b.reindex_ocr().unwrap());
            std::thread::sleep(Duration::from_millis(10));
            let worker = std::thread::spawn(move || {
                let mut pending = vec![(job, row)];
                LiveLibrary::flush_pending_ocr_batch(
                    &a,
                    loop_gen,
                    &mut pending,
                    &mut None,
                    &mut |_| {},
                    &mut 0,
                    &None,
                );
            });
            std::thread::sleep(Duration::from_millis(10));
            drop(writer);
            ui.join().unwrap();
            worker.join().unwrap();
            assert!(
                lib.item_ocr_for_test(ItemId(1)).is_none(),
                "stale pre-reindex row survived in round {round}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    struct ProbeCountingOcrEngine {
        available: std::sync::atomic::AtomicBool,
        availability_calls: AtomicUsize,
        language_info_calls: AtomicUsize,
    }

    impl ProbeCountingOcrEngine {
        fn new(available: bool) -> Self {
            Self {
                available: std::sync::atomic::AtomicBool::new(available),
                availability_calls: AtomicUsize::new(0),
                language_info_calls: AtomicUsize::new(0),
            }
        }
    }

    impl OcrEngine for ProbeCountingOcrEngine {
        fn engine_id(&self) -> &str {
            "counting-mock"
        }

        fn availability(&self) -> OcrAvailability {
            self.availability_calls.fetch_add(1, Ordering::SeqCst);
            if self.available.load(Ordering::SeqCst) {
                OcrAvailability::Available {
                    engine_id: "counting-mock".to_string(),
                    label: "Counting Mock OCR".to_string(),
                }
            } else {
                OcrAvailability::Unavailable {
                    reason: "No mock OCR".to_string(),
                    setup_hint: "Install mock OCR".to_string(),
                }
            }
        }

        fn extract_text(&self, _path: &Path) -> std::result::Result<String, OcrError> {
            Ok(String::new())
        }

        fn language_info(&self) -> Option<OcrLanguageInfo> {
            self.language_info_calls.fetch_add(1, Ordering::SeqCst);
            Some(OcrLanguageInfo {
                installed: vec!["eng".to_string()],
                active: vec!["eng".to_string()],
                missing: Vec::new(),
                auto_mode: true,
            })
        }
    }

    #[test]
    fn default_ocr_state_is_unprobed_and_makes_zero_engine_probes() {
        let default_state = OcrBackfillState::default();
        assert!(
            default_state.cached_availability.is_none(),
            "OcrBackfillState::default() must start with cached_availability == None"
        );
        assert!(default_state.cached_languages.is_none());

        let engine = Arc::new(ProbeCountingOcrEngine::new(true));
        let state = OcrBackfillState::from_engine(Arc::clone(&engine) as Arc<dyn OcrEngine>);
        assert!(state.cached_availability.is_none());
        assert!(state.cached_languages.is_none());
        assert_eq!(engine.availability_calls.load(Ordering::SeqCst), 0);
        assert_eq!(engine.language_info_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn refresh_ocr_environment_skips_language_info_when_unavailable_and_preserves_pause_on_initial_probe()
     {
        let (lib, dir) = make_ocr_fixture("lazy-probe-transition", &[]);
        // Freshly opened library starts unprobed.
        assert!(lib.ocr_state.lock().unwrap().cached_availability.is_none());
        let initial_status = lib.ocr_status();
        assert!(!initial_status.probed);
        assert!(!initial_status.available);

        // 1. Initial probe when available (None -> Available) MUST NOT unpause a paused queue.
        let engine = Arc::new(ProbeCountingOcrEngine::new(true));
        lib.set_ocr_engine_unprobed_for_test(Arc::clone(&engine) as Arc<dyn OcrEngine>);
        lib.set_ocr_paused(true);
        assert!(!lib.ocr_status().probed);
        assert!(lib.ocr_status().paused);

        let (avail, should_wake) = lib.refresh_ocr_environment_with_transition();
        assert!(avail.is_available());
        assert!(lib.ocr_status().probed);
        assert!(
            !should_wake,
            "None -> Available initial probe must not report became_available"
        );
        assert!(
            lib.ocr_status().paused,
            "None -> Available initial probe must not unpause a paused queue"
        );
        assert_eq!(engine.availability_calls.load(Ordering::SeqCst), 1);
        assert_eq!(engine.language_info_calls.load(Ordering::SeqCst), 1);
        assert!(lib.ocr_status().languages.is_some());

        // 2. When unavailable, language_info() MUST NOT be called.
        let unavail_engine = Arc::new(ProbeCountingOcrEngine::new(false));
        lib.set_ocr_engine_unprobed_for_test(Arc::clone(&unavail_engine) as Arc<dyn OcrEngine>);
        lib.set_ocr_paused(true);

        let (avail, should_wake) = lib.refresh_ocr_environment_with_transition();
        assert!(!avail.is_available());
        assert!(!should_wake);
        assert_eq!(unavail_engine.availability_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            unavail_engine.language_info_calls.load(Ordering::SeqCst),
            0,
            "unavailable probe must skip language_info()"
        );
        assert!(lib.ocr_status().languages.is_none());

        // 3. Subsequent Unavailable -> Available transition DOES wake and resume the queue.
        unavail_engine.available.store(true, Ordering::SeqCst);
        let (avail, should_wake) = lib.refresh_ocr_environment_with_transition();
        assert!(avail.is_available());
        assert!(
            should_wake,
            "Some(Unavailable) -> Some(Available) must wake OCR worker"
        );
        assert!(
            !lib.ocr_status().paused,
            "Some(Unavailable) -> Some(Available) resumes the queue"
        );
        assert_eq!(unavail_engine.availability_calls.load(Ordering::SeqCst), 2);
        assert_eq!(unavail_engine.language_info_calls.load(Ordering::SeqCst), 1);
        assert!(lib.ocr_status().languages.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
