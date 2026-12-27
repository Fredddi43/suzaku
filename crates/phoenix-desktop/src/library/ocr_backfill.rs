//! Priority-scheduled, non-blocking background OCR indexing (`item_ocr`, schema v23).
//!
//! Uses [`phoenix_ai::scheduler::BackfillQueue`] with `ViewportNow` > `CurrentFolder` >
//! `BackgroundIdle` priority tiers and retry caps. All image decoding and OS OCR inference run
//! on a dedicated background worker thread outside any SQLite write transaction. Persisted rows
//! store both positive extractions and negative markers keyed by `(file_mtime_ns, file_size)` and
//! `catalog_size` so restarts never re-scan unchanged or textless images.
//!
//! Respects Read-Only Mode (skips all SQLite writes and background worker runs) and locked-folder
//! privacy (excludes password-protected folders that are not unlocked this session).

use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use phoenix_ai::ocr::{NativeOcrEngine, OcrAvailability, OcrEngine, OcrError, enqueue_ocr_job};
use phoenix_ai::scheduler::{BackfillJob, BackfillPriority, BackfillQueue, SchedulerConfig};
use phoenix_core::{Folder, FolderId, ItemId, MediaKind, Result};
use phoenix_db::ocr::{ItemOcrRow, OCR_CAPABLE_EXTS_SQL, OCR_STALE_SQL, OcrProgressCounts};
use rusqlite::OptionalExtension;
use rusqlite::types::Value;

use super::exif_backfill::{file_mtime_and_size, locked_folders_clause};
use super::{LiveLibrary, now_ms, open_read_only, storage_err};

/// Maximum background-idle candidates queued per scan pass.
const OCR_SEED_BATCH: usize = 256;
/// Pause between OCR jobs so interactive scrolling, search, and imports stay responsive.
const OCR_STEP_PAUSE: Duration = Duration::from_millis(25);
/// Run a passive WAL checkpoint after this many OCR write commits.
const OCR_CHECKPOINT_EVERY: usize = 16;

/// Snapshot of OCR backfill configuration, engine availability, and progress for Settings UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrBackfillStatus {
    pub enabled: bool,
    pub paused: bool,
    pub running: bool,
    pub available: bool,
    pub engine_label: String,
    pub setup_hint: Option<String>,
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
        let avail = NativeOcrEngine::new().availability();
        Self {
            enabled: true,
            paused: false,
            running: false,
            available: avail.is_available(),
            engine_label: avail.label().to_string(),
            setup_hint: avail.setup_hint().map(ToString::to_string),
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
    pub(crate) counts: OcrProgressCounts,
    running: bool,
    scan_requested: bool,
    wake_requested: bool,
}

impl Default for OcrBackfillState {
    fn default() -> Self {
        Self {
            queue: BackfillQueue::new(SchedulerConfig {
                max_concurrency: 1,
                max_retries: 2,
                idle_only: false,
                paused: false,
            }),
            enabled: true,
            engine: Arc::new(NativeOcrEngine::new()),
            counts: OcrProgressCounts::default(),
            running: false,
            scan_requested: false,
            wake_requested: false,
        }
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
    modified_at: i64,
}

impl LiveLibrary {
    /// Replaces the OCR engine (for deterministic unit/integration tests without OS OCR).
    #[cfg(test)]
    pub(crate) fn set_ocr_engine_for_test(&self, engine: Arc<dyn OcrEngine>) {
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        state.engine = engine;
    }

    /// Returns the host OCR engine's availability.
    pub fn ocr_availability(&self) -> OcrAvailability {
        let engine = {
            let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&state.engine)
        };
        engine.availability()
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

    /// Current OCR backfill status and progress counts for Settings UI.
    pub fn ocr_status(&self) -> OcrBackfillStatus {
        let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        let avail = state.engine.availability();
        let snap = state.queue.progress_snapshot();
        OcrBackfillStatus {
            enabled: state.enabled,
            paused: state.queue.config().paused,
            running: state.running,
            available: avail.is_available(),
            engine_label: avail.label().to_string(),
            setup_hint: avail.setup_hint().map(ToString::to_string),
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

    /// Check only this item's ancestor chains. UNION terminates even on a folder cycle.
    /// Re-evaluate on the writer transaction too, since a folder may relock during recognition.
    fn unlocked_ocr_source(
        &self,
        conn: &rusqlite::Connection,
        item_id: ItemId,
    ) -> Result<Option<OcrSource>> {
        let mut stmt = conn
            .prepare_cached(
                "WITH RECURSIVE ancestors(id) AS (
                SELECT folder_id FROM item_folders WHERE item_id = ?1
                UNION
                SELECT f.parent_id FROM folders f JOIN ancestors a ON f.id = a.id
                WHERE f.parent_id IS NOT NULL
             )
             SELECT f.id, f.eagle_extra_json FROM folders f JOIN ancestors a ON f.id = a.id
             WHERE f.eagle_extra_json IS NOT NULL",
            )
            .map_err(storage_err)?;
        let mut rows = stmt.query([item_id.0]).map_err(storage_err)?;
        while let Some(row) = rows.next().map_err(storage_err)? {
            let extra: String = row.get(1).map_err(storage_err)?;
            if Folder::password_verifier_from_extra_json(&extra).is_some() {
                let id = FolderId(row.get(0).map_err(storage_err)?);
                if !self
                    .exif_unlocked_folders
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&id)
                {
                    return Ok(None);
                }
            }
        }
        conn.prepare_cached(
            "SELECT eagle_id, name, ext, size_bytes, modified_at_ms FROM items
             WHERE id = ?1 AND trashed_at_ms IS NULL AND kind = 'image'",
        )
        .map_err(storage_err)?
        .query_row([item_id.0], |r| {
            Ok(OcrSource {
                eagle_id: r.get(0)?,
                name: r.get(1)?,
                ext: r.get(2)?,
                size: r.get(3)?,
                modified_at: r.get(4)?,
            })
        })
        .optional()
        .map_err(storage_err)
    }

    fn process_ocr_item_on(
        &self,
        conn: &rusqlite::Connection,
        item_id: ItemId,
        engine: &dyn OcrEngine,
        force: bool,
    ) -> Result<OcrJobOutcome> {
        let Some(source) = self.unlocked_ocr_source(conn, item_id)? else {
            return Ok(OcrJobOutcome::Skipped);
        };
        if !phoenix_db::ocr::is_ocr_capable_ext(&source.ext) {
            return Ok(OcrJobOutcome::Skipped);
        }
        let Some(path) =
            self.resolve_original_asset_only_on_disk(&source.eagle_id, &source.name, &source.ext)
        else {
            return Ok(OcrJobOutcome::FailedTransient(format!(
                "original file missing for item {}",
                item_id.0
            )));
        };
        let Some((file_mtime_ns, file_size)) = file_mtime_and_size(&path) else {
            return Ok(OcrJobOutcome::FailedTransient(format!(
                "file metadata unavailable for {}",
                path.display()
            )));
        };

        let prior = phoenix_db::ocr::get_item_ocr(conn, item_id)?;
        if !force
            && prior
                .as_ref()
                .is_some_and(|existing| existing.matches_file(file_mtime_ns, file_size))
            && conn
                .query_row(
                    "SELECT catalog_size IS ?2 FROM item_ocr WHERE item_id = ?1",
                    rusqlite::params![item_id.0, source.size],
                    |r| r.get::<_, bool>(0),
                )
                .optional()
                .map_err(storage_err)?
                .unwrap_or(false)
        {
            return Ok(OcrJobOutcome::Skipped);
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
                return Ok(OcrJobOutcome::FailedTransient(msg));
            }
            Err(OcrError::Unavailable(msg)) => {
                return Ok(OcrJobOutcome::EngineUnavailable(msg));
            }
        };

        let mut db = self.lock_writer_ready()?;
        if self.is_read_only()
            || (!force
                && !self
                    .ocr_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .enabled)
        {
            return Ok(OcrJobOutcome::Skipped);
        }
        if file_mtime_and_size(&path) != Some((file_mtime_ns, file_size)) {
            return Ok(OcrJobOutcome::FailedTransient(
                "Image changed during OCR".into(),
            ));
        }
        let outcome = Self::with_backfill_pragmas(&mut db, |db| {
            let (outcome, _) = self.run_bookkeeping_tx(db, |tx| {
                let Some(current) = self.unlocked_ocr_source(tx, item_id)? else {
                    return Ok((false, OcrJobOutcome::Skipped));
                };
                if current != source {
                    return Ok((
                        false,
                        OcrJobOutcome::FailedTransient("Item changed during OCR".into()),
                    ));
                }
                phoenix_db::ocr::upsert_item_ocr(tx, &row)?;
                Ok((
                    true,
                    OcrJobOutcome::Indexed {
                        item_id,
                        text: row.ocr_text,
                    },
                ))
            })?;
            Ok::<_, phoenix_core::PhoenixError>(outcome)
        })?;
        // Initial and final pass counts are authoritative. Update progress in constant time
        // between them, including while a long-running backfill is paused.
        if let OcrJobOutcome::Indexed { text, .. } = &outcome {
            let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            if prior.is_none() {
                state.counts.indexed += 1;
            }
            if prior.is_some_and(|r| r.has_text) {
                state.counts.with_text = state.counts.with_text.saturating_sub(1);
            }
            state.counts.with_text += u64::from(!text.is_empty());
        }
        Ok(outcome)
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
                    let scan = {
                        let mut state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                        if !state.wake_requested
                            || !state.enabled
                            || state.queue.config().paused
                            || lib.is_read_only()
                            || !state.engine.availability().is_available()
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
        drop(first_lib);

        // Each new scan includes lower IDs invalidated by Eagle or a folder unlock.
        let mut cursor = -1;
        let mut writes_since_checkpoint = 0usize;
        loop {
            let Some(lib) = weak.upgrade() else {
                break;
            };
            if lib.is_read_only() {
                break;
            }
            let (enabled, paused, queue_empty) = {
                let state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    state.enabled,
                    state.queue.config().paused,
                    state.queue.is_empty(),
                )
            };
            if !enabled || paused || (queue_empty && !scan) {
                break;
            }
            if queue_empty {
                match lib.seed_ocr_background_batch(&read_conn, &mut cursor, OCR_SEED_BATCH) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            match lib.run_next_ocr_job_on(&read_conn, true) {
                Ok(Some((_, OcrJobOutcome::Indexed { item_id, text }))) => {
                    writes_since_checkpoint += 1;
                    on_update(Some((item_id, text)));
                    if writes_since_checkpoint >= OCR_CHECKPOINT_EVERY {
                        writes_since_checkpoint = 0;
                        if let Some(ref cp) = checkpointer {
                            let _ = cp.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                        }
                    }
                    std::thread::sleep(OCR_STEP_PAUSE);
                }
                Ok(Some((_, OcrJobOutcome::Skipped))) => {}
                Ok(Some((_, OcrJobOutcome::FailedTransient(_)))) => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(Some((_, OcrJobOutcome::EngineUnavailable(_)))) | Ok(None) | Err(_) => {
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
}
