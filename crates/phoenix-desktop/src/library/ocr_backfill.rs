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

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use phoenix_ai::ocr::{
    NativeOcrEngine, OCR_MODEL_ID, OcrAvailability, OcrEngine, OcrError, enqueue_ocr_job,
};
use phoenix_ai::scheduler::{BackfillJob, BackfillPriority, BackfillQueue, SchedulerConfig};
use phoenix_core::{FolderId, ItemId, MediaKind, Result};
use phoenix_db::ocr::{ItemOcrRow, OCR_CAPABLE_EXTS_SQL, OCR_STALE_SQL, OcrProgressCounts};
use rusqlite::types::Value;

use super::exif_backfill::file_mtime_and_size;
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
    pub(crate) seed_cursor: i64,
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
            seed_cursor: 0,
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

fn locked_folders_clause(locked: &HashSet<FolderId>, binds: &mut Vec<Value>) -> Option<String> {
    if locked.is_empty() {
        return None;
    }
    let mut sorted: Vec<u32> = locked.iter().map(|f| f.0).collect();
    sorted.sort_unstable();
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
            running: self.ocr_backfill_running.load(Ordering::Acquire),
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

    /// Invalidates any cached OCR record for `item_id` (e.g. after editing/replacing a file on disk)
    /// and queues a high-priority `ViewportNow` extraction.
    pub fn invalidate_and_queue_ocr(&self, item_id: ItemId) -> Result<()> {
        if self.is_read_only() {
            return Ok(());
        }
        {
            let mut db = self.lock_writer_ready()?;
            if self.is_read_only() {
                return Ok(());
            }
            Self::with_backfill_pragmas(&mut db, |db| -> Result<()> {
                self.run_bookkeeping_tx(db, |tx| {
                    phoenix_db::ocr::delete_item_ocr(tx, item_id)?;
                    Ok((true, ()))
                })?;
                Ok(())
            })?;
        }
        self.enqueue_ocr_items(&[item_id], BackfillPriority::ViewportNow);
        Ok(())
    }

    /// Checks whether `item_id`'s persisted `item_ocr` row is stale compared to the file on disk
    /// (mtime or byte size changed). If stale, deletes the row and queues fresh `ViewportNow` OCR.
    pub fn invalidate_ocr_if_file_changed(&self, item_id: ItemId, path: &Path) -> Result<bool> {
        if self.is_read_only() {
            return Ok(false);
        }
        let Some((mtime_ns, file_size)) = file_mtime_and_size(path) else {
            return Ok(false);
        };
        let conn = open_read_only(&self.db_path)?;
        let Some(existing) = phoenix_db::ocr::get_item_ocr(&conn, item_id)? else {
            return Ok(false);
        };
        if existing.matches_file(mtime_ns, file_size) {
            return Ok(false);
        }
        self.invalidate_and_queue_ocr(item_id)?;
        Ok(true)
    }

    /// Seeds up to `limit` unindexed/stale active unlocked still images into `BackfillQueue` at
    /// `BackgroundIdle` priority.
    pub(crate) fn seed_ocr_background_batch(
        &self,
        conn: &rusqlite::Connection,
        limit: usize,
    ) -> Result<usize> {
        let after = {
            let state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            state.seed_cursor
        };
        let unlocked = self
            .exif_unlocked_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let locked = phoenix_db::folders::locked_folder_ids_in_conn(conn, &unlocked)?;
        let mut binds = vec![Value::Integer(after), Value::Integer(limit as i64)];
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
            state.seed_cursor = last;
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

        let outcome = self.process_ocr_item_on(conn, job.item_id, engine.as_ref(), false)?;
        let mut state = self.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
        match &outcome {
            OcrJobOutcome::Indexed { .. } | OcrJobOutcome::Skipped => {
                state.queue.mark_succeeded(&job);
            }
            OcrJobOutcome::FailedTransient(_) => {
                state.queue.mark_failed(&job);
            }
            OcrJobOutcome::EngineUnavailable(_) => {
                // Re-queue without burning retry budget and pause.
                state.queue.mark_failed(&job);
                state.queue.pause();
            }
        }
        Ok(Some((job, outcome)))
    }

    fn process_ocr_item_on(
        &self,
        conn: &rusqlite::Connection,
        item_id: ItemId,
        engine: &dyn OcrEngine,
        force: bool,
    ) -> Result<OcrJobOutcome> {
        let meta: Option<(String, String, String, String, Option<i64>)> = conn
            .query_row(
                "SELECT eagle_id, name, ext, kind, trashed_at_ms
                 FROM items WHERE id = ?1",
                [i64::from(item_id.0)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .ok();
        let Some((eagle_id, name, ext, kind_str, trashed_at_ms)) = meta else {
            return Ok(OcrJobOutcome::Skipped);
        };
        if trashed_at_ms.is_some()
            || !kind_str.eq_ignore_ascii_case("image")
            || !phoenix_db::ocr::is_ocr_capable_ext(&ext)
        {
            return Ok(OcrJobOutcome::Skipped);
        }
        let Some(path) = self.resolve_original_asset_only_on_disk(&eagle_id, &name, &ext) else {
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

        if !force
            && let Some(existing) = phoenix_db::ocr::get_item_ocr(conn, item_id)?
            && existing.matches_file(file_mtime_ns, file_size)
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

        let text = row.ocr_text.clone();
        self.write_ocr_rows(&[row])?;
        Ok(OcrJobOutcome::Indexed { item_id, text })
    }

    /// Writes `rows` into `item_ocr` in a single bookkeeping transaction so `FastCatalog` stays
    /// valid. Skips all writes in Read-Only Mode.
    pub(crate) fn write_ocr_rows(&self, rows: &[ItemOcrRow]) -> Result<usize> {
        if rows.is_empty() || self.is_read_only() {
            return Ok(0);
        }
        let mut db = self.lock_writer_ready()?;
        if self.is_read_only() {
            return Ok(0);
        }
        Self::with_backfill_pragmas(&mut db, |db| {
            let (written, _) = self.run_bookkeeping_tx(db, |tx| {
                let written = phoenix_db::ocr::upsert_item_ocr_batch(tx, rows)?;
                Ok((written > 0, written))
            })?;
            Ok(written)
        })
    }

    /// Starts the non-blocking background OCR worker thread (at most one per library).
    /// No-op in Read-Only Mode, when OCR is disabled, or when no local OCR engine is installed.
    pub fn spawn_ocr_backfill(
        lib: &Arc<Self>,
        on_update: impl Fn(Option<(ItemId, String)>) + Send + Sync + 'static,
    ) {
        if lib.is_read_only() {
            return;
        }
        {
            let state = lib.ocr_state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.enabled || !state.engine.availability().is_available() {
                return;
            }
        }
        if lib
            .ocr_backfill_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let weak = Arc::downgrade(lib);
        let on_update = Arc::new(on_update);
        let spawned = std::thread::Builder::new()
            .name("suzaku-ocr-backfill".into())
            .spawn(move || {
                Self::run_ocr_backfill_loop(&weak, &*on_update);
                if let Some(lib) = weak.upgrade() {
                    lib.ocr_backfill_running.store(false, Ordering::Release);
                    let _ = lib.refresh_ocr_counts();
                    on_update(None);
                }
            });
        if spawned.is_err() {
            lib.ocr_backfill_running.store(false, Ordering::Release);
        }
    }

    fn run_ocr_backfill_loop(
        weak: &Weak<Self>,
        on_update: &(dyn Fn(Option<(ItemId, String)>) + Send + Sync),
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
        let _ = first_lib.refresh_ocr_counts();
        drop(first_lib);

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
            if !enabled {
                break;
            }
            if paused {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            if queue_empty {
                match lib.seed_ocr_background_batch(&read_conn, OCR_SEED_BATCH) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            match lib.run_next_ocr_job_on(&read_conn, true) {
                Ok(Some((_, OcrJobOutcome::Indexed { item_id, text }))) => {
                    writes_since_checkpoint += 1;
                    let _ = lib.refresh_ocr_counts();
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

/// Ensures [`OCR_MODEL_ID`] is referenced cleanly.
#[allow(dead_code)]
pub(crate) const OCR_JOB_MODEL: &str = OCR_MODEL_ID;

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
    use std::sync::atomic::AtomicUsize;

    struct MockOcrEngine {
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
            lib.invalidate_ocr_if_file_changed(ItemId(1), &poster_path)
                .expect("invalidate")
        );
        assert!(lib.item_ocr_for_test(ItemId(1)).is_none());

        let rerun = lib.run_ocr_for_item_now(ItemId(1), false).expect("rerun");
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
