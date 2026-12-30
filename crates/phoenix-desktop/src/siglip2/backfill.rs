//! Priority-scheduled, non-blocking background SigLIP2 embedding worker and per-library
//! `PHXEMBED` sidecar persistence.
//!
//! - Sidecar path: `<layout.cache_dir>/siglip2_embeddings.phxembed` (machine-local for portable
//!   libraries so cloud drives are never thrashed; never written in Read-Only Mode).
//! - Bookkeeping: uses existing `ai_jobs` table (`job_kind = 'siglip2_embed'`,
//!   `model_id = 'siglip2-base-patch16-224'`, `status = 'done'`) with zero SQLite schema changes.
//! - Priority order: `ViewportNow` > `CurrentFolder` > `BackgroundIdle` via `BackfillQueue`.
//! - Privacy & Safety: strictly excludes locked folders (and descendants) from BOTH background
//!   embedding generation AND semantic search / Find Similar; zero writes & zero workers in
//!   Read-Only Mode; enforces `MAX_EMBEDDING_ITEMS` cap so RAM stays bounded.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use phoenix_ai::embeddings::{EmbeddingIndex, InMemoryEmbeddingIndex, MAX_EMBEDDING_ITEMS};
use phoenix_ai::scheduler::{BackfillJob, BackfillPriority, BackfillQueue, SchedulerConfig};
use phoenix_core::{FolderId, ItemId, Result, now_ms};
use rusqlite::OptionalExtension;
use rusqlite::types::Value;

use super::inference::Siglip2Embedder;
use super::{EMBEDDING_DIM, JOB_KIND, MODEL_ID};
use crate::library::exif_backfill::{file_mtime_and_size, locked_folders_clause};
use crate::library::{LiveLibrary, open_read_only, storage_err};

/// Sidecar filename inside the library's machine-local cache directory.
pub const SIDECAR_FILE: &str = "siglip2_embeddings.phxembed";
/// Maximum background-idle candidates scanned per SQLite batch.
const SEED_BATCH: usize = 256;
/// Flush dirty sidecar to disk after this many new/updated vectors.
const SAVE_EVERY_UPDATES: usize = 16;
/// Flush dirty sidecar to disk after this duration if any updates happened.
const SAVE_MAX_AGE: Duration = Duration::from_secs(5);
/// Small pause between background items so interactive UI stays snappy.
const STEP_PAUSE: Duration = Duration::from_millis(20);

/// Snapshot of SigLIP2 indexing state for the AI Settings card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Siglip2BackfillStatus {
    pub paused: bool,
    pub running: bool,
    pub total_eligible: u64,
    pub indexed: u64,
    pub pending: usize,
    pub in_flight: usize,
    pub completed: u64,
    pub failed: u64,
    pub cap_reached: bool,
    pub max_items: usize,
}

impl Default for Siglip2BackfillStatus {
    fn default() -> Self {
        Self {
            paused: false,
            running: false,
            total_eligible: 0,
            indexed: 0,
            pending: 0,
            in_flight: 0,
            completed: 0,
            failed: 0,
            cap_reached: false,
            max_items: MAX_EMBEDDING_ITEMS,
        }
    }
}

pub(crate) struct Siglip2BackfillState {
    pub(crate) index: InMemoryEmbeddingIndex,
    pub(crate) loaded: bool,
    pub(crate) dirty: bool,
    pub(crate) unsaved_updates: usize,
    pub(crate) last_saved: Option<Instant>,
    pub(crate) queue: BackfillQueue,
    pub(crate) total_eligible: u64,
    /// Number of indexed vectors belonging to currently active, unlocked images. Kept in sync
    /// on count refresh / lock transitions so AI Settings never leaks locked-folder counts or
    /// shows `indexed > total_eligible`.
    pub(crate) visible_indexed: Option<u64>,
    pub(crate) generation: u64,
    pub(crate) running: bool,
    pub(crate) scan_requested: bool,
    pub(crate) wake_requested: bool,
}

impl Default for Siglip2BackfillState {
    fn default() -> Self {
        Self {
            index: InMemoryEmbeddingIndex::with_max_items(EMBEDDING_DIM, MAX_EMBEDDING_ITEMS),
            loaded: false,
            dirty: false,
            unsaved_updates: 0,
            last_saved: None,
            queue: BackfillQueue::new(SchedulerConfig {
                max_concurrency: 1,
                max_retries: 2,
                idle_only: false,
                paused: false,
            }),
            total_eligible: 0,
            visible_indexed: None,
            generation: 0,
            running: false,
            scan_requested: false,
            wake_requested: false,
        }
    }
}

/// Outcome of semantic reverse-image lookup for a library item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticSimilarOutcome {
    /// Source item has a stored SigLIP2 embedding; returns ranked active, unlocked match IDs.
    Matches(Vec<u32>),
    /// Source item is active and unlocked but has no stored SigLIP2 embedding yet; caller may
    /// fall back to palette / OKLab / pHash ranking.
    NoEmbedding,
    /// Source item is locked (inside a password-protected vault) or trashed; caller must NOT
    /// fall through to palette / pHash ranking.
    Blocked,
}

pub(crate) fn new_siglip2_state() -> Mutex<Siglip2BackfillState> {
    Mutex::new(Siglip2BackfillState::default())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Siglip2JobOutcome {
    Indexed { item_id: ItemId },
    Skipped,
    CapacityReached,
    FailedTransient(String),
}

struct ImageSource {
    eagle_id: String,
    name: String,
    ext: String,
    modified_at_ms: i64,
    done_stamp_ms: Option<i64>,
}

fn enqueue_siglip2_job(queue: &mut BackfillQueue, item_id: ItemId, priority: BackfillPriority) {
    queue.push(BackfillJob {
        item_id,
        model_id: MODEL_ID.to_string(),
        priority,
    });
}

impl LiveLibrary {
    /// Machine-local per-library sidecar path (`<layout.cache_dir>/siglip2_embeddings.phxembed`).
    pub fn siglip2_sidecar_path(&self) -> PathBuf {
        self.layout.cache_dir.join(SIDECAR_FILE)
    }

    /// Configures an explicit embedding dimension and item cap (used by unit tests).
    #[cfg(test)]
    pub(crate) fn reset_siglip2_index_for_test(&self, dim: usize, max_items: usize) {
        let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        state.index = InMemoryEmbeddingIndex::with_max_items(dim, max_items);
        state.loaded = true;
        state.dirty = false;
        state.unsaved_updates = 0;
        state.queue.reset_for_reindex();
    }

    /// Directly inserts an embedding into the in-memory index (used by unit tests).
    #[cfg(test)]
    pub(crate) fn upsert_siglip2_vector_for_test(
        &self,
        item_id: ItemId,
        vector: &[f32],
    ) -> Result<()> {
        let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        state.loaded = true;
        state.index.upsert(item_id, vector)?;
        state.dirty = true;
        state.unsaved_updates += 1;
        Ok(())
    }

    /// Lazily loads the persisted `PHXEMBED` sidecar into RAM (read-only safe; runs off UI thread),
    /// immediately pruning any vectors whose items were trashed or deleted before the sidecar was
    /// loaded so stale items never resurrect into RAM or consume `MAX_EMBEDDING_ITEMS` slots.
    pub fn ensure_siglip2_loaded(&self) {
        {
            let state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.loaded {
                return;
            }
        }
        let path = self.siglip2_sidecar_path();
        let mut loaded = if path.is_file() {
            InMemoryEmbeddingIndex::load_from_file(&path).ok()
        } else {
            None
        };
        let mut pruned_any = false;
        if let Some(ref mut disk_index) = loaded
            && !disk_index.is_empty()
            && let Ok(conn) = open_read_only(&self.db_path)
            && let Ok(mut stmt) = conn.prepare("SELECT id FROM items WHERE trashed_at_ms IS NULL")
            && let Ok(rows) = stmt.query_map([], |r| r.get::<_, u32>(0))
        {
            let active: HashSet<u32> = rows.flatten().collect();
            let stale: Vec<ItemId> = disk_index
                .ids()
                .iter()
                .copied()
                .filter(|id| !active.contains(&id.0))
                .collect();
            for id in stale {
                if disk_index.remove(id).unwrap_or(false) {
                    pruned_any = true;
                }
            }
        }
        let should_flush = {
            let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.loaded {
                return;
            }
            if let Some(mut disk_index) = loaded {
                let cap = state.index.max_items().unwrap_or(MAX_EMBEDDING_ITEMS);
                disk_index.set_max_items(Some(cap));
                if state.index.is_empty() {
                    state.index = disk_index;
                    if pruned_any {
                        state.dirty = true;
                        state.unsaved_updates += 1;
                    }
                }
            }
            state.loaded = true;
            state.visible_indexed = None;
            pruned_any && !self.is_read_only()
        };
        if should_flush {
            let _ = self.flush_siglip2_index();
        }
    }

    /// Atomically persists the in-memory embedding index if dirty. Strict no-op in Read-Only Mode.
    pub fn flush_siglip2_index(&self) -> Result<bool> {
        if self.is_read_only() {
            return Ok(false);
        }
        let path = self.siglip2_sidecar_path();
        let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.dirty {
            return Ok(false);
        }
        state.index.save_to_file(&path)?;
        state.dirty = false;
        state.unsaved_updates = 0;
        state.last_saved = Some(Instant::now());
        Ok(true)
    }

    /// Current SigLIP2 indexing status snapshot for UI (never touches disk or SQLite).
    pub fn siglip2_status(&self) -> Siglip2BackfillStatus {
        let state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        let snap = state.queue.progress_snapshot();
        let indexed = match state.visible_indexed {
            Some(v) => v.min(state.total_eligible),
            None => state.index.len() as u64,
        };
        Siglip2BackfillStatus {
            paused: state.queue.config().paused,
            running: state.running,
            total_eligible: state.total_eligible,
            indexed,
            pending: snap.pending,
            in_flight: snap.in_flight,
            completed: snap.completed,
            failed: snap.failed,
            cap_reached: state.index.is_at_capacity(),
            max_items: state.index.max_items().unwrap_or(MAX_EMBEDDING_ITEMS),
        }
    }

    pub fn set_siglip2_paused(&self, paused: bool) {
        {
            let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            if paused {
                state.queue.pause();
            } else {
                state.queue.resume();
            }
        }
        if paused && !self.is_read_only() {
            let _ = self.flush_siglip2_index();
        }
    }

    /// Enqueues image IDs at `priority` (promoting lower-tier jobs). No-op in Read-Only Mode.
    pub fn enqueue_siglip2_items(&self, ids: &[ItemId], priority: BackfillPriority) {
        if ids.is_empty() || self.is_read_only() {
            return;
        }
        let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.index.is_at_capacity() {
            return;
        }
        for &id in ids {
            enqueue_siglip2_job(&mut state.queue, id, priority);
        }
        state.wake_requested = true;
    }

    /// Removes vectors for trashed or permanently deleted items so they never appear in semantic
    /// results, and flushes the updated sidecar when writable.
    pub fn remove_siglip2_embeddings(&self, ids: &[ItemId]) {
        if ids.is_empty() {
            return;
        }
        let removed_any = {
            let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed_count = 0u64;
            for &id in ids {
                if state.index.remove(id).unwrap_or(false) {
                    removed_count += 1;
                }
            }
            if removed_count > 0 {
                state.dirty = true;
                state.unsaved_updates += 1;
                if let Some(vis) = &mut state.visible_indexed {
                    *vis = vis.saturating_sub(removed_count);
                }
            }
            removed_count > 0
        };
        if removed_any && !self.is_read_only() {
            let _ = self.flush_siglip2_index();
        }
    }

    /// Removes any vectors whose items are no longer active in SQLite (e.g. after `empty_trash`).
    pub fn prune_non_active_siglip2_embeddings(&self) {
        let indexed_ids: Vec<ItemId> = {
            let state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.index.is_empty() {
                return;
            }
            state.index.ids().to_vec()
        };
        let Ok(conn) = open_read_only(&self.db_path) else {
            return;
        };
        let active: HashSet<u32> = conn
            .prepare("SELECT id FROM items WHERE trashed_at_ms IS NULL")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get::<_, u32>(0))
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let stale: Vec<ItemId> = indexed_ids
            .into_iter()
            .filter(|id| !active.contains(&id.0))
            .collect();
        self.remove_siglip2_embeddings(&stale);
    }

    /// Clears all persisted SigLIP2 vectors, deletes the sidecar file, and clears `ai_jobs`
    /// rows for SigLIP2 so the library can be cleanly re-indexed. Blocked in Read-Only Mode.
    pub fn clear_siglip2_index(&self) -> Result<usize> {
        if self.is_read_only() {
            return Ok(0);
        }
        let mut db = self.lock_writer_ready()?;
        if self.is_read_only() {
            return Ok(0);
        }
        let removed_jobs = Self::with_backfill_pragmas(&mut db, |db| {
            let (removed, _) = self.run_bookkeeping_tx(db, |tx| {
                let n = tx
                    .execute(
                        "DELETE FROM ai_jobs WHERE job_kind = ?1 AND model_id = ?2",
                        rusqlite::params![JOB_KIND, MODEL_ID],
                    )
                    .map_err(storage_err)?;
                Ok((n > 0, n))
            })?;
            Ok::<_, phoenix_core::PhoenixError>(removed)
        })?;
        let removed_vecs = {
            let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            state.generation = state.generation.wrapping_add(1);
            let n = state.index.len();
            state.index.clear();
            state.loaded = true;
            state.dirty = false;
            state.unsaved_updates = 0;
            state.visible_indexed = Some(0);
            state.queue.reset_for_reindex();
            state.scan_requested = true;
            state.wake_requested = true;
            n
        };
        drop(db);
        let path = self.siglip2_sidecar_path();
        let _ = fs::remove_file(&path);
        let _ = self.refresh_siglip2_counts();
        Ok(removed_vecs.max(removed_jobs))
    }

    /// Refreshes total active unlocked still-image count AND currently visible (unlocked) indexed
    /// count from SQLite (read-only safe) so re-locking a vault never leaks locked item counts.
    pub fn refresh_siglip2_counts(&self) -> Result<u64> {
        let conn = open_read_only(&self.db_path)?;
        let unlocked = self.siglip2_unlocked_snapshot();
        let locked = phoenix_db::folders::locked_folder_ids_in_conn(&conn, &unlocked)?;
        let mut binds: Vec<Value> = Vec::new();
        let locked_sql = locked_folders_clause(&locked, &mut binds)
            .map(|c| format!(" AND {c}"))
            .unwrap_or_default();
        let sql = format!(
            "SELECT i.id FROM items i WHERE i.trashed_at_ms IS NULL AND i.kind = 'image'{locked_sql}"
        );
        let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
        let visible_ids: HashSet<u32> = stmt
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                r.get::<_, u32>(0)
            })
            .map_err(storage_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(storage_err)?;
        let total = visible_ids.len() as u64;
        let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        let visible_indexed = state
            .index
            .ids()
            .iter()
            .filter(|id| visible_ids.contains(&id.0))
            .count() as u64;
        state.total_eligible = total;
        state.visible_indexed = Some(visible_indexed);
        Ok(total)
    }

    fn siglip2_unlocked_snapshot(&self) -> HashSet<FolderId> {
        self.exif_unlocked_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn siglip2_locked_folders(&self, conn: &rusqlite::Connection) -> Result<Vec<FolderId>> {
        let unlocked = self.siglip2_unlocked_snapshot();
        Ok(
            phoenix_db::folders::locked_folder_ids_in_conn(conn, &unlocked)?
                .into_iter()
                .collect(),
        )
    }

    /// Builds a fast lookup of active, unlocked item IDs (from `FastCatalog` if warm, else SQLite).
    fn active_unlocked_filter(&self, extra_locked: &[FolderId]) -> Result<AllowedItems> {
        let conn = open_read_only(&self.db_path)?;
        let mut locked_vec = self.siglip2_locked_folders(&conn)?;
        for &fid in extra_locked {
            if !locked_vec.contains(&fid) {
                locked_vec.push(fid);
            }
        }
        if let Some(allowed) = self.with_fresh_catalog(|cat| {
            let visible = cat.visible_active(&locked_vec);
            let mut ids = HashSet::with_capacity(visible.len() as usize);
            for slot in visible.iter() {
                ids.insert(cat.ids[slot as usize]);
            }
            ids
        }) {
            return Ok(AllowedItems(allowed));
        }
        let locked_set: HashSet<FolderId> = locked_vec.into_iter().collect();
        let mut binds: Vec<Value> = Vec::new();
        let locked_sql = locked_folders_clause(&locked_set, &mut binds)
            .map(|c| format!(" AND {c}"))
            .unwrap_or_default();
        let sql = format!("SELECT i.id FROM items i WHERE i.trashed_at_ms IS NULL{locked_sql}");
        let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
        let ids: HashSet<u32> = stmt
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                r.get::<_, u32>(0)
            })
            .map_err(storage_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(storage_err)?;
        Ok(AllowedItems(ids))
    }

    /// Ranks non-trashed, non-locked images by cosine similarity to `query_vec` (best first).
    pub fn search_siglip2_embedding(
        &self,
        query_vec: &[f32],
        top_k: usize,
        extra_locked: &[FolderId],
    ) -> Result<Vec<u32>> {
        self.ensure_siglip2_loaded();
        let allowed = self.active_unlocked_filter(extra_locked)?;
        let state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.index.is_empty() {
            return Ok(Vec::new());
        }
        let hits = state
            .index
            .search_where(query_vec, top_k, |id| allowed.contains(id))?;
        Ok(hits.into_iter().map(|(id, _)| id.0).collect())
    }

    /// Reverse-image semantic similarity for a stored library item.
    /// - Returns [`SemanticSimilarOutcome::Blocked`] when `item_id` is locked or trashed so
    ///   callers never fall through to palette / pHash ranking on a protected item.
    /// - Returns [`SemanticSimilarOutcome::NoEmbedding`] when `item_id` is active and unlocked
    ///   but has no stored SigLIP2 embedding yet.
    /// - Returns [`SemanticSimilarOutcome::Matches`] with ranked active, unlocked items otherwise.
    pub fn find_similar_by_siglip2(
        &self,
        item_id: ItemId,
        top_k: usize,
    ) -> Result<SemanticSimilarOutcome> {
        self.ensure_siglip2_loaded();
        let allowed = self.active_unlocked_filter(&[])?;
        if !allowed.contains(item_id) {
            return Ok(SemanticSimilarOutcome::Blocked);
        }
        let state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.index.contains(item_id) {
            return Ok(SemanticSimilarOutcome::NoEmbedding);
        }
        let hits = state
            .index
            .find_similar_to_item_where(item_id, top_k, |id| allowed.contains(id))?;
        Ok(SemanticSimilarOutcome::Matches(
            hits.into_iter().map(|(id, _)| id.0).collect(),
        ))
    }

    /// Seeds up to `limit` unindexed or stale active unlocked images into `BackfillQueue` at
    /// `BackgroundIdle` priority.
    pub(crate) fn seed_siglip2_background_batch(
        &self,
        conn: &rusqlite::Connection,
        after: &mut i64,
        limit: usize,
    ) -> Result<usize> {
        if self.is_read_only() {
            return Ok(0);
        }
        let unlocked = self.siglip2_unlocked_snapshot();
        let locked = phoenix_db::folders::locked_folder_ids_in_conn(conn, &unlocked)?;
        let mut binds = vec![
            Value::Text(JOB_KIND.to_string()),
            Value::Text(MODEL_ID.to_string()),
            Value::Integer(*after),
            Value::Integer(limit as i64),
        ];
        let locked_sql = locked_folders_clause(&locked, &mut binds)
            .map(|c| format!(" AND {c}"))
            .unwrap_or_default();
        let sql = format!(
            "SELECT i.id, i.modified_at_ms, aj.updated_at_ms
             FROM items i
             LEFT JOIN ai_jobs aj
               ON aj.item_id = i.id
              AND aj.job_kind = ?1
              AND aj.model_id = ?2
              AND aj.status = 'done'
             WHERE i.id > ?3
               AND i.trashed_at_ms IS NULL
               AND i.kind = 'image'
               {locked_sql}
             ORDER BY i.id
             LIMIT ?4"
        );
        let mut stmt = conn.prepare(&sql).map_err(storage_err)?;
        let rows: Vec<(i64, i64, Option<i64>)> = stmt
            .query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(storage_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(storage_err)?;

        let scanned = rows.len();
        if let Some(&(last_id, _, _)) = rows.last() {
            *after = last_id;
        }
        let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.index.is_at_capacity() {
            return Ok(0);
        }
        for (raw_id, modified_at_ms, done_stamp) in rows {
            let Ok(uid) = u32::try_from(raw_id) else {
                continue;
            };
            let item_id = ItemId(uid);
            let is_fresh =
                done_stamp.is_some_and(|s| s >= modified_at_ms) && state.index.contains(item_id);
            if !is_fresh {
                enqueue_siglip2_job(&mut state.queue, item_id, BackfillPriority::BackgroundIdle);
            }
        }
        Ok(scanned)
    }

    fn load_siglip2_source(
        conn: &rusqlite::Connection,
        item_id: ItemId,
        locked_folders: &[FolderId],
    ) -> Result<Option<ImageSource>> {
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
            "SELECT i.eagle_id, i.name, i.ext, i.modified_at_ms, aj.updated_at_ms
             FROM items i
             LEFT JOIN ai_jobs aj
               ON aj.item_id = i.id
              AND aj.job_kind = ?2
              AND aj.model_id = ?3
              AND aj.status = 'done'
             WHERE i.id = ?1
               AND i.trashed_at_ms IS NULL
               AND i.kind = 'image'",
        )
        .map_err(storage_err)?
        .query_row(rusqlite::params![item_id.0, JOB_KIND, MODEL_ID], |r| {
            Ok(ImageSource {
                eagle_id: r.get(0)?,
                name: r.get(1)?,
                ext: r.get(2)?,
                modified_at_ms: r.get(3)?,
                done_stamp_ms: r.get(4)?,
            })
        })
        .optional()
        .map_err(storage_err)
    }

    /// Processes a single claimed item: checks read-only, locked-folder privacy, freshness,
    /// embeds off-transaction via `embedder`, re-checks privacy & generation, upserts into
    /// `InMemoryEmbeddingIndex`, and records `'done'` in `ai_jobs`.
    pub(crate) fn process_siglip2_item_on(
        &self,
        conn: &rusqlite::Connection,
        item_id: ItemId,
        embedder: &dyn Siglip2Embedder,
        expected_gen: u64,
    ) -> Result<Siglip2JobOutcome> {
        if self.is_read_only() {
            return Ok(Siglip2JobOutcome::Skipped);
        }
        let (already_in_index, at_capacity) = {
            let state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation != expected_gen {
                return Ok(Siglip2JobOutcome::Skipped);
            }
            (state.index.contains(item_id), state.index.is_at_capacity())
        };
        if at_capacity && !already_in_index {
            return Ok(Siglip2JobOutcome::CapacityReached);
        }

        let locked_folders = self.siglip2_locked_folders(conn)?;
        let Some(source) = Self::load_siglip2_source(conn, item_id, &locked_folders)? else {
            return Ok(Siglip2JobOutcome::Skipped);
        };
        // Prefer thumbnail when present (much faster to decode to 224x224); fall back to original.
        // Never use a thumbnail's mtime to advance `ai_jobs.updated_at_ms` ahead of
        // `items.modified_at_ms`, or a regenerated thumbnail could mask a later edit to the item.
        let (path, is_original) = if let Some(thumb) = self.resolve_thumb_for_item(item_id) {
            (thumb, false)
        } else if let Some(orig) =
            self.resolve_original_asset_only_on_disk(&source.eagle_id, &source.name, &source.ext)
        {
            (orig, true)
        } else {
            return Ok(Siglip2JobOutcome::FailedTransient(format!(
                "image file missing for item {}",
                item_id.0
            )));
        };
        let stamp_ms = if is_original {
            let orig_mtime_ms = file_mtime_and_size(&path)
                .map(|(mtime_ns, _)| mtime_ns / 1_000_000)
                .unwrap_or(0);
            source.modified_at_ms.max(orig_mtime_ms)
        } else {
            source.modified_at_ms
        };
        if already_in_index && source.done_stamp_ms.is_some_and(|s| s >= stamp_ms) {
            return Ok(Siglip2JobOutcome::Skipped);
        }

        // Run ONNX vision inference outside any SQLite transaction or state mutex.
        let vector = match embedder.embed_image_path(&path) {
            Ok(v) => v,
            Err(e) => return Ok(Siglip2JobOutcome::FailedTransient(e.to_string())),
        };

        // Re-check read-only mode, locked-folder privacy, active status, and generation before commit.
        if self.is_read_only() {
            return Ok(Siglip2JobOutcome::Skipped);
        }
        let mut db = self.lock_writer_ready()?;
        if self.is_read_only() {
            return Ok(Siglip2JobOutcome::Skipped);
        }
        let still_allowed = Self::with_backfill_pragmas(&mut db, |db| {
            let (ok, _) = self.run_bookkeeping_tx(db, |tx| {
                let locked = self.siglip2_locked_folders(tx)?;
                if !locked.is_empty()
                    && !phoenix_db::folders::locked_item_ids_among_in_conn(tx, &[item_id], &locked)?
                        .is_empty()
                {
                    return Ok((false, false));
                }
                let active: bool = tx
                    .prepare_cached(
                        "SELECT 1 FROM items WHERE id = ?1 AND trashed_at_ms IS NULL AND kind = 'image'",
                    )
                    .map_err(storage_err)?
                    .query_row([item_id.0], |_| Ok(()))
                    .optional()
                    .map_err(storage_err)?
                    .is_some();
                if !active {
                    return Ok((false, false));
                }
                let now = now_ms();
                tx.execute(
                    "INSERT INTO ai_jobs (item_id, job_kind, model_id, status, attempts, last_error, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, ?3, 'done', 0, NULL, ?4, ?5)
                     ON CONFLICT(item_id, job_kind, model_id) DO UPDATE SET
                         status = 'done',
                         attempts = 0,
                         last_error = NULL,
                         updated_at_ms = excluded.updated_at_ms",
                    rusqlite::params![item_id.0, JOB_KIND, MODEL_ID, now, stamp_ms],
                )
                .map_err(storage_err)?;
                Ok((true, true))
            })?;
            Ok::<_, phoenix_core::PhoenixError>(ok)
        })?;
        drop(db);

        if !still_allowed {
            return Ok(Siglip2JobOutcome::Skipped);
        }

        let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation != expected_gen {
            return Ok(Siglip2JobOutcome::Skipped);
        }
        let was_present = state.index.contains(item_id);
        if state.index.is_at_capacity() && !was_present {
            return Ok(Siglip2JobOutcome::CapacityReached);
        }
        state.index.upsert(item_id, &vector)?;
        if !was_present && let Some(vis) = &mut state.visible_indexed {
            *vis += 1;
        }
        state.dirty = true;
        state.unsaved_updates += 1;
        Ok(Siglip2JobOutcome::Indexed { item_id })
    }

    /// Claims and runs one job from the priority queue synchronously (used by worker & tests).
    pub(crate) fn run_next_siglip2_job_on(
        &self,
        conn: &rusqlite::Connection,
        embedder: &dyn Siglip2Embedder,
    ) -> Result<Option<(BackfillJob, Siglip2JobOutcome)>> {
        if self.is_read_only() {
            return Ok(None);
        }
        let (job, gen_id) = {
            let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.queue.config().paused {
                return Ok(None);
            }
            let Some(job) = state.queue.claim_batch(1, true).into_iter().next() else {
                return Ok(None);
            };
            (job, state.generation)
        };
        let outcome = self
            .process_siglip2_item_on(conn, job.item_id, embedder, gen_id)
            .unwrap_or_else(|e| Siglip2JobOutcome::FailedTransient(e.to_string()));
        let should_flush = {
            let mut state = self.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            match &outcome {
                Siglip2JobOutcome::Indexed { .. } | Siglip2JobOutcome::Skipped => {
                    state.queue.mark_succeeded(&job);
                }
                Siglip2JobOutcome::CapacityReached => {
                    state.queue.mark_succeeded(&job);
                    state.queue.pause();
                }
                Siglip2JobOutcome::FailedTransient(_) => {
                    state.queue.mark_failed(&job);
                }
            }
            state.dirty
                && (state.unsaved_updates >= SAVE_EVERY_UPDATES
                    || state.last_saved.is_none_or(|t| t.elapsed() >= SAVE_MAX_AGE))
        };
        if should_flush {
            let _ = self.flush_siglip2_index();
        }
        Ok(Some((job, outcome)))
    }

    /// Starts the non-blocking background SigLIP2 embedding worker (at most one per library).
    /// Immediate no-op in Read-Only Mode or when paused.
    pub fn spawn_siglip2_backfill(
        lib: &Arc<Self>,
        scan: bool,
        embedder_loader: impl Fn() -> std::result::Result<Arc<dyn Siglip2Embedder>, String>
        + Send
        + 'static,
        mut on_update: impl FnMut() + Send + 'static,
    ) {
        if lib.is_read_only() {
            return;
        }
        {
            let mut state = lib.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.queue.config().paused || state.index.is_at_capacity() {
                return;
            }
            state.scan_requested |= scan;
            state.wake_requested = true;
            if state.running {
                return;
            }
            state.running = true;
        }
        let weak: Weak<Self> = Arc::downgrade(lib);
        let spawned = std::thread::Builder::new()
            .name("suzaku-siglip2-backfill".into())
            .spawn(move || {
                loop {
                    let (db_path, scan) = {
                        let Some(lib) = weak.upgrade() else {
                            break;
                        };
                        if lib.is_read_only() {
                            let mut state =
                                lib.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
                            state.running = false;
                            break;
                        }
                        lib.ensure_siglip2_loaded();
                        let _ = lib.refresh_siglip2_counts();
                        let scan = {
                            let mut state =
                                lib.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
                            if !state.wake_requested
                                || state.queue.config().paused
                                || state.index.is_at_capacity()
                                || lib.is_read_only()
                            {
                                state.running = false;
                                break;
                            }
                            state.wake_requested = false;
                            std::mem::take(&mut state.scan_requested)
                        };
                        (lib.db_path.clone(), scan)
                    };
                    // Load embedder and open read connection without holding a strong `Arc<LiveLibrary>`
                    // so library switches can drop the old library immediately.
                    let Ok(embedder) = embedder_loader() else {
                        if let Some(lib) = weak.upgrade() {
                            let mut state =
                                lib.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
                            state.running = false;
                        }
                        break;
                    };
                    let Ok(conn) = open_read_only(&db_path) else {
                        if let Some(lib) = weak.upgrade() {
                            let mut state =
                                lib.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
                            state.running = false;
                        }
                        break;
                    };
                    let mut after = 0i64;
                    let mut exhausted = !scan;
                    loop {
                        // Re-upgrade on EVERY inner-loop iteration (never hold strong `Arc` across
                        // sleeps or the full backfill pass).
                        let step = {
                            let Some(lib) = weak.upgrade() else {
                                break;
                            };
                            if lib.is_read_only() {
                                break;
                            }
                            {
                                let state =
                                    lib.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
                                if state.queue.config().paused || state.index.is_at_capacity() {
                                    break;
                                }
                            }
                            match lib.run_next_siglip2_job_on(&conn, embedder.as_ref()) {
                                Ok(Some((_, Siglip2JobOutcome::Indexed { .. }))) => Some(true),
                                Ok(Some((_, Siglip2JobOutcome::CapacityReached))) => {
                                    on_update();
                                    break;
                                }
                                Ok(Some(_)) => Some(false),
                                Ok(None) => {
                                    if exhausted {
                                        break;
                                    }
                                    match lib.seed_siglip2_background_batch(
                                        &conn, &mut after, SEED_BATCH,
                                    ) {
                                        Ok(0) => {
                                            exhausted = true;
                                            Some(false)
                                        }
                                        Ok(_) => Some(false),
                                        Err(_) => break,
                                    }
                                }
                                Err(_) => break,
                            }
                        };
                        if step == Some(true) {
                            on_update();
                            std::thread::sleep(STEP_PAUSE);
                        }
                    }
                    if let Some(lib) = weak.upgrade() {
                        let _ = lib.flush_siglip2_index();
                        let _ = lib.refresh_siglip2_counts();
                        on_update();
                    } else {
                        break;
                    }
                }
            });
        if spawned.is_err() {
            let mut state = lib.siglip2_state.lock().unwrap_or_else(|e| e.into_inner());
            state.running = false;
        }
    }
}

struct AllowedItems(HashSet<u32>);

impl AllowedItems {
    fn contains(&self, id: ItemId) -> bool {
        self.0.contains(&id.0)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use phoenix_core::{
        ContentRating, EagleId, Filter, Item, MediaKind, SortDir, SortKey, TagId, TagPredicate,
    };
    use phoenix_db::PhoenixDb;
    use phoenix_db::items::ItemRepository;

    use super::*;
    use crate::filters::{ExtraQuery, SearchScope, SimilarSet};
    use crate::image_search::ImageSource;
    use crate::library::LiveQuery;
    use crate::state::ColorFilterBucket;

    struct MockEmbedder {
        dim: usize,
        image_vecs: Mutex<HashMap<String, Vec<f32>>>,
        text_vecs: Mutex<HashMap<String, Vec<f32>>>,
        image_calls: AtomicUsize,
    }

    impl MockEmbedder {
        fn new(dim: usize, images: Vec<(&str, Vec<f32>)>, texts: Vec<(&str, Vec<f32>)>) -> Self {
            Self {
                dim,
                image_vecs: Mutex::new(
                    images
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                ),
                text_vecs: Mutex::new(texts.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
                image_calls: AtomicUsize::new(0),
            }
        }

        fn image_call_count(&self) -> usize {
            self.image_calls.load(Ordering::SeqCst)
        }
    }

    impl Siglip2Embedder for MockEmbedder {
        fn dimension(&self) -> usize {
            self.dim
        }

        fn embed_image_path(&self, path: &Path) -> Result<Vec<f32>> {
            self.image_calls.fetch_add(1, Ordering::SeqCst);
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let map = self.image_vecs.lock().unwrap();
            let vec = map
                .get(name)
                .cloned()
                .unwrap_or_else(|| vec![1.0; self.dim]);
            crate::siglip2::inference::l2_normalize(vec)
        }

        fn embed_image_rgba(&self, _w: u32, _h: u32, _rgba: &[u8]) -> Result<Vec<f32>> {
            crate::siglip2::inference::l2_normalize(vec![1.0; self.dim])
        }

        fn embed_text(&self, text: &str) -> Result<Vec<f32>> {
            let map = self.text_vecs.lock().unwrap();
            let vec = map
                .get(text)
                .cloned()
                .unwrap_or_else(|| vec![1.0; self.dim]);
            crate::siglip2::inference::l2_normalize(vec)
        }
    }

    fn make_siglip2_fixture(tag: &str, specs: &[(u32, &str, &str)]) -> (Arc<LiveLibrary>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-siglip2-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        let eagle_root = dir.join("Siglip2.library");
        fs::create_dir_all(eagle_root.join("images")).expect("images dir");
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
            for &(id, name, ext) in specs {
                let eagle_id = format!("SIGLIP{id:06}");
                let info = eagle_root.join("images").join(format!("{eagle_id}.info"));
                fs::create_dir_all(&info).expect("info dir");
                let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([200, 100, 50, 255]));
                let img_path = info.join(format!("{name}.{ext}"));
                img.save(&img_path).expect("save test png");
                let size_bytes = fs::metadata(&img_path).unwrap().len();
                items.push(Item {
                    id: ItemId(id),
                    eagle_id: EagleId(eagle_id),
                    name: name.to_string(),
                    ext: ext.to_string(),
                    kind: MediaKind::Image,
                    size_bytes,
                    width: 16,
                    height: 16,
                    duration_ms: None,
                    created_at_ms: i64::from(id) * 1_000,
                    modified_at_ms: i64::from(id) * 1_000,
                    rating: (id % 6) as u8,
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
        let lib = Arc::new(LiveLibrary::open(&db_path).expect("open LiveLibrary"));
        (lib, dir)
    }

    #[test]
    fn sidecar_persistence_reload_without_reindexing_cap_and_trash_delete_cleanup() {
        let (lib, dir) = make_siglip2_fixture(
            "persist-cap-trash",
            &[
                (1, "sunset", "png"),
                (2, "ocean", "png"),
                (3, "forest", "png"),
                (4, "mountain", "png"),
            ],
        );
        // Set a small cap (3 items) to exercise MAX_EMBEDDING_ITEMS enforcement.
        lib.reset_siglip2_index_for_test(4, 3);
        let embedder = Arc::new(MockEmbedder::new(
            4,
            vec![
                ("sunset.png", vec![1.0, 0.0, 0.0, 0.0]),
                ("ocean.png", vec![0.8, 0.6, 0.0, 0.0]),
                ("forest.png", vec![0.0, 1.0, 0.0, 0.0]),
                ("mountain.png", vec![0.0, 0.0, 1.0, 0.0]),
            ],
            vec![("sunset", vec![1.0, 0.0, 0.0, 0.0])],
        ));
        let conn = open_read_only(&lib.db_path).unwrap();

        // Priority scheduling: enqueue in reverse order, verify ViewportNow -> CurrentFolder -> BackgroundIdle.
        lib.enqueue_siglip2_items(&[ItemId(3)], BackfillPriority::BackgroundIdle);
        lib.enqueue_siglip2_items(&[ItemId(2)], BackfillPriority::CurrentFolder);
        lib.enqueue_siglip2_items(&[ItemId(1)], BackfillPriority::ViewportNow);

        let (j1, o1) = lib
            .run_next_siglip2_job_on(&conn, embedder.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(j1.item_id, ItemId(1));
        assert_eq!(o1, Siglip2JobOutcome::Indexed { item_id: ItemId(1) });

        let (j2, o2) = lib
            .run_next_siglip2_job_on(&conn, embedder.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(j2.item_id, ItemId(2));
        assert_eq!(o2, Siglip2JobOutcome::Indexed { item_id: ItemId(2) });

        let (j3, o3) = lib
            .run_next_siglip2_job_on(&conn, embedder.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(j3.item_id, ItemId(3));
        assert_eq!(o3, Siglip2JobOutcome::Indexed { item_id: ItemId(3) });

        // Cap of 3 is now reached; item 4 must NOT exceed capacity and cap_reached must be true.
        assert!(lib.siglip2_status().cap_reached);
        assert_eq!(lib.siglip2_status().indexed, 3);
        let calls_before_cap = embedder.image_call_count();
        let o4 = lib
            .process_siglip2_item_on(&conn, ItemId(4), embedder.as_ref(), 0)
            .unwrap();
        assert_eq!(o4, Siglip2JobOutcome::CapacityReached);
        assert_eq!(embedder.image_call_count(), calls_before_cap);

        // Flush sidecar to disk.
        assert!(lib.flush_siglip2_index().unwrap());
        assert!(lib.siglip2_sidecar_path().is_file());

        // Simulate restart: reopen LiveLibrary, load sidecar, seed background scan -> unchanged
        // items 1, 2, 3 are NOT re-indexed!
        let db_path = lib.db_path.clone();
        drop(lib);
        let reopened = Arc::new(LiveLibrary::open(&db_path).expect("reopen"));
        reopened.ensure_siglip2_loaded();
        assert_eq!(reopened.siglip2_status().indexed, 3);
        let ro_conn = open_read_only(&reopened.db_path).unwrap();
        let mut after = 0;
        reopened
            .seed_siglip2_background_batch(&ro_conn, &mut after, 32)
            .unwrap();
        // Only item 4 (not yet indexed) should be queued; items 1, 2, 3 are already fresh.
        let calls_before_reopen = embedder.image_call_count();
        let (j4, o4_reopen) = reopened
            .run_next_siglip2_job_on(&ro_conn, embedder.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(j4.item_id, ItemId(4));
        assert_eq!(o4_reopen, Siglip2JobOutcome::Indexed { item_id: ItemId(4) });
        assert!(
            reopened
                .run_next_siglip2_job_on(&ro_conn, embedder.as_ref())
                .unwrap()
                .is_none(),
            "unchanged items 1..=3 must not be re-indexed after restart"
        );
        assert_eq!(embedder.image_call_count(), calls_before_reopen + 1);

        // Trashing item 1 immediately removes its vector from memory & disk so it never matches.
        reopened
            .batch_move_to_trash(&[ItemId(1)], now_ms())
            .unwrap();
        let hits = reopened
            .search_siglip2_embedding(&[1.0, 0.0, 0.0, 0.0], 10, &[])
            .unwrap();
        assert!(
            !hits.contains(&1),
            "trashed item must not appear in semantic hits"
        );
        assert_eq!(hits[0], 2);

        // Empty trash permanently deletes item 1 and keeps index clean.
        reopened.empty_trash().unwrap();
        assert_eq!(reopened.siglip2_status().indexed, 3);
        let hits_after_purge = reopened
            .search_siglip2_embedding(&[1.0, 0.0, 0.0, 0.0], 10, &[])
            .unwrap();
        assert!(!hits_after_purge.contains(&1));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_mode_blocks_all_writes_and_background_indexing() {
        let (lib, dir) = make_siglip2_fixture("readonly", &[(1, "sun", "png")]);
        lib.reset_siglip2_index_for_test(4, 100);
        lib.set_read_only_mode(true);
        let embedder = Arc::new(MockEmbedder::new(
            4,
            vec![("sun.png", vec![1.0, 0.0, 0.0, 0.0])],
            vec![],
        ));
        let conn = open_read_only(&lib.db_path).unwrap();

        lib.enqueue_siglip2_items(&[ItemId(1)], BackfillPriority::ViewportNow);
        assert_eq!(lib.siglip2_status().pending, 0);
        assert!(
            lib.run_next_siglip2_job_on(&conn, embedder.as_ref())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            lib.process_siglip2_item_on(&conn, ItemId(1), embedder.as_ref(), 0)
                .unwrap(),
            Siglip2JobOutcome::Skipped
        );
        let mut after = 0;
        assert_eq!(
            lib.seed_siglip2_background_batch(&conn, &mut after, 32)
                .unwrap(),
            0
        );
        assert!(!lib.flush_siglip2_index().unwrap());
        assert!(!lib.siglip2_sidecar_path().exists());
        assert_eq!(lib.clear_siglip2_index().unwrap(), 0);
        assert_eq!(embedder.image_call_count(), 0);

        let jobs_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ai_jobs WHERE job_kind = ?1",
                [JOB_KIND],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(jobs_count, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_folder_privacy_blocks_indexing_semantic_search_and_find_similar() {
        let (lib, dir) = make_siglip2_fixture(
            "locked-privacy",
            &[
                (1, "public_a", "png"),
                (2, "public_b", "png"),
                (3, "secret_vault", "png"),
            ],
        );
        lib.reset_siglip2_index_for_test(4, 100);
        lib.exec_sql_for_test(
            r#"INSERT INTO folders (id, name, eagle_extra_json) VALUES (50, 'Vault', '{"password":"hash"}');
               INSERT INTO folders (id, name, parent_id) VALUES (51, 'NestedVault', 50);
               INSERT INTO item_folders (item_id, folder_id) VALUES (3, 51);"#,
        );
        let embedder = Arc::new(MockEmbedder::new(
            4,
            vec![
                ("public_a.png", vec![1.0, 0.0, 0.0, 0.0]),
                ("public_b.png", vec![0.7, 0.7, 0.0, 0.0]),
                ("secret_vault.png", vec![0.99, 0.1, 0.0, 0.0]),
            ],
            vec![],
        ));
        let conn = open_read_only(&lib.db_path).unwrap();

        // 1. Background seeding & direct processing NEVER decode or embed locked item 3.
        let mut after = 0;
        lib.seed_siglip2_background_batch(&conn, &mut after, 32)
            .unwrap();
        while lib
            .run_next_siglip2_job_on(&conn, embedder.as_ref())
            .unwrap()
            .is_some()
        {}
        assert_eq!(embedder.image_call_count(), 2);
        assert_eq!(lib.siglip2_status().indexed, 2);
        // Even an explicit ViewportNow request for item 3 is skipped without calling embedder.
        assert_eq!(
            lib.process_siglip2_item_on(&conn, ItemId(3), embedder.as_ref(), 0)
                .unwrap(),
            Siglip2JobOutcome::Skipped
        );
        assert_eq!(embedder.image_call_count(), 2);

        // 2. Suppose item 3 WAS embedded earlier while unlocked, and the folder is now locked again:
        // neither semantic search nor Find Similar may leak item 3!
        lib.upsert_siglip2_vector_for_test(ItemId(3), &[0.99, 0.1, 0.0, 0.0])
            .unwrap();
        let search_hits = lib
            .search_siglip2_embedding(&[1.0, 0.0, 0.0, 0.0], 10, &[])
            .unwrap();
        assert_eq!(search_hits, vec![1, 2], "locked item 3 must never leak");

        let similar_hits = match lib.find_similar_by_siglip2(ItemId(1), 10).unwrap() {
            SemanticSimilarOutcome::Matches(hits) => hits,
            other => panic!("expected Matches, got {other:?}"),
        };
        assert_eq!(
            similar_hits,
            vec![2],
            "Find Similar must exclude locked item 3"
        );

        // 3. Find Similar on locked item 3 itself MUST return Blocked and NEVER fall through
        //    to palette/pHash search even when item 3 shares palette colours with public items!
        let red_bin = i64::from(phoenix_media::palette::srgb_to_oklab_bin(235, 30, 30));
        lib.exec_sql_for_test(&format!(
            "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin) VALUES
             (1, 0, 235, 30, 30, 0.9, {red_bin}),
             (3, 0, 235, 30, 30, 0.9, {red_bin});"
        ));
        crate::library::tests::install_catalog(&lib);
        assert_eq!(
            lib.find_similar_by_siglip2(ItemId(3), 10).unwrap(),
            SemanticSimilarOutcome::Blocked
        );
        let mut s = crate::state::DesktopState {
            live_library: Some(Arc::clone(&lib)),
            ..crate::state::DesktopState::default()
        };
        s.start_image_search(ImageSource::Item(ItemId(3)));
        assert!(
            s.extra.similar.is_none(),
            "Find Similar on locked source item must never fall through to palette/pHash"
        );

        // 4. Visible counts exclude locked item 3 so indexed <= total_eligible (no vault leak).
        lib.refresh_siglip2_counts().unwrap();
        let locked_status = lib.siglip2_status();
        assert_eq!(locked_status.total_eligible, 2);
        assert_eq!(locked_status.indexed, 2);
        assert!(locked_status.indexed <= locked_status.total_eligible);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn semantic_ranking_composes_with_filters_in_fast_catalog_and_sql_fallback() {
        let (lib, dir) = make_siglip2_fixture(
            "filter-compose",
            &[
                (1, "alpha", "png"),
                (2, "beta", "png"),
                (3, "gamma", "png"),
                (4, "delta", "png"),
            ],
        );
        // Assign folder 10 to items 1, 2, 3; tag 7 ("nature") to items 2 and 3; rating 5 to item 3, rating 4 to item 2.
        lib.exec_sql_for_test(
            r#"INSERT INTO folders (id, name) VALUES (10, 'Trips');
               INSERT INTO item_folders (item_id, folder_id) VALUES (1, 10), (2, 10), (3, 10);
               INSERT INTO tags (id, name) VALUES (7, 'nature');
               INSERT INTO item_tags (item_id, tag_id, source, suggested, updated_at_ms) VALUES (2, 7, 'manual', 0, 1000), (3, 7, 'manual', 0, 1000);
               UPDATE items SET rating = 5 WHERE id = 3;
               UPDATE items SET rating = 4 WHERE id = 2;
               UPDATE items SET rating = 2 WHERE id = 1;
               INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                 VALUES (2, 0, 230, 30, 30, 0.9, 10), (3, 0, 235, 35, 35, 0.9, 10);"#,
        );

        // Semantic ranking puts item 4 first, then 3, then 2, then 1 (intentionally reverse of ID & name order!).
        let query = LiveQuery {
            folder: Some(FolderId(10)),
            search: "warm evening glow".to_string(),
            filter: Filter {
                min_rating: Some(4),
                tags: vec![TagPredicate::Has(TagId(7))],
                ..Filter::default()
            },
            include_subfolders: true,
            orientation: None,
            color: Some(ColorFilterBucket::Red),
            untagged_only: false,
            unsorted_only: false,
            trash_view: false,
            sort_key: SortKey::Name,
            sort_dir: SortDir::Asc,
            extra: ExtraQuery {
                scope: SearchScope {
                    visual_meaning: true,
                    ..SearchScope::default()
                },
                semantic: Some(SimilarSet {
                    ids: Arc::new(vec![4, 3, 2, 1]),
                    token: 42,
                    label: "warm evening glow".to_string(),
                }),
                ..ExtraQuery::default()
            },
        };

        // 1. SQL fallback (before FastCatalog is installed): intersects folder+tag+rating+color
        //    and preserves semantic order [3, 2] (NOT alphabetical [2, 3]!).
        let sql_snap = lib.query_snapshot(&query, None).expect("sql snapshot");
        assert_eq!(sql_snap.ids, vec![3, 2]);

        // 2. FastCatalog path: exact same filtered set and exact same semantic order [3, 2]!
        crate::library::tests::install_catalog(&lib);
        let fast_snap = lib.query_snapshot(&query, None).expect("fast snapshot");
        assert_eq!(fast_snap.ids, vec![3, 2]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_similar_uses_siglip2_when_present_and_falls_back_to_palette_when_absent() {
        let (lib, dir) = make_siglip2_fixture(
            "find-similar-fallback",
            &[
                (1, "red_cat", "png"),
                (2, "blue_cat", "png"),
                (3, "red_car", "png"),
                (4, "unindexed_red", "png"),
            ],
        );
        // Make items 1, 3, 4 visually red in palette; item 2 visually blue in palette.
        let red_bin = i64::from(phoenix_media::palette::srgb_to_oklab_bin(235, 30, 30));
        let blue_bin = i64::from(phoenix_media::palette::srgb_to_oklab_bin(20, 40, 230));
        lib.exec_sql_for_test(&format!(
            "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin) VALUES
             (1, 0, 235, 30, 30, 0.9, {red_bin}),
             (2, 0, 20, 40, 230, 0.9, {blue_bin}),
             (3, 0, 240, 25, 25, 0.9, {red_bin}),
             (4, 0, 235, 30, 30, 0.9, {red_bin});"
        ));
        crate::library::tests::install_catalog(&lib);

        // Give items 1 and 2 near-identical semantic embeddings ("cats"), while item 3 is orthogonal ("car").
        // Leave item 4 WITHOUT a SigLIP2 embedding.
        lib.reset_siglip2_index_for_test(4, 100);
        lib.upsert_siglip2_vector_for_test(ItemId(1), &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        lib.upsert_siglip2_vector_for_test(ItemId(2), &[0.98, 0.2, 0.0, 0.0])
            .unwrap();
        lib.upsert_siglip2_vector_for_test(ItemId(3), &[0.0, 0.0, 1.0, 0.0])
            .unwrap();

        // 1. Find similar on item 1 uses SigLIP2 -> ranks blue_cat (2) above red_car (3)!
        let mut s = crate::state::DesktopState {
            live_library: Some(Arc::clone(&lib)),
            ..crate::state::DesktopState::default()
        };
        s.start_image_search(ImageSource::Item(ItemId(1)));
        let semantic_ids: Vec<u32> = s
            .extra
            .similar
            .as_ref()
            .expect("siglip2 similar results")
            .ids
            .to_vec();
        assert_eq!(
            semantic_ids[0], 2,
            "semantic similarity ranks cat above car"
        );
        assert!(!semantic_ids.contains(&1));

        // 2. Find similar on item 4 (no stored embedding) seamlessly falls back to palette/OKLab!
        s.clear_image_search();
        // Rewrite item 4's PNG as pure red so Descriptor::from_image matches red_bin.
        let red_path = dir
            .join("Siglip2.library")
            .join("images")
            .join("SIGLIP000004.info")
            .join("unindexed_red.png");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([235, 30, 30, 255]))
            .save(&red_path)
            .unwrap();
        s.start_image_search(ImageSource::Item(ItemId(4)));
        let fallback_ids: Vec<u32> = s
            .extra
            .similar
            .as_ref()
            .expect("fallback palette results")
            .ids
            .to_vec();
        assert!(
            fallback_ids.contains(&1) && fallback_ids.contains(&3),
            "fallback must rank palette-similar red items: {fallback_ids:?}"
        );
        assert!(!fallback_ids.contains(&2));
        assert!(!fallback_ids.contains(&4));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lazy_load_prunes_items_trashed_or_deleted_before_sidecar_was_loaded() {
        let (lib, dir) =
            make_siglip2_fixture("lazy-prune", &[(1, "one", "png"), (2, "two", "png")]);
        lib.reset_siglip2_index_for_test(4, 100);
        lib.upsert_siglip2_vector_for_test(ItemId(1), &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        lib.upsert_siglip2_vector_for_test(ItemId(2), &[0.0, 1.0, 0.0, 0.0])
            .unwrap();
        assert!(lib.flush_siglip2_index().unwrap());
        let db_path = lib.db_path.clone();
        drop(lib);

        // Reopen fresh library (sidecar NOT loaded yet), trash & purge item 1 BEFORE load.
        let reopened = Arc::new(LiveLibrary::open(&db_path).expect("reopen"));
        reopened
            .batch_move_to_trash(&[ItemId(1)], now_ms())
            .unwrap();
        reopened.empty_trash().unwrap();

        // Now trigger lazy load: deleted item 1 must be immediately pruned from memory & disk!
        reopened.ensure_siglip2_loaded();
        reopened.refresh_siglip2_counts().unwrap();
        assert_eq!(reopened.siglip2_status().indexed, 1);
        let hits = reopened
            .search_siglip2_embedding(&[1.0, 0.0, 0.0, 0.0], 10, &[])
            .unwrap();
        assert_eq!(hits, vec![2]);

        // Reopening a third time proves the pruned sidecar was flushed to disk too.
        let reopened2 = Arc::new(LiveLibrary::open(&db_path).expect("reopen2"));
        let disk = InMemoryEmbeddingIndex::load_from_file(&reopened2.siglip2_sidecar_path())
            .expect("load pruned sidecar");
        assert!(!disk.contains(ItemId(1)));
        assert!(disk.contains(ItemId(2)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnail_mtime_does_not_mask_subsequent_item_edits() {
        let (lib, dir) = make_siglip2_fixture("thumb-stamp", &[(1, "photo", "png")]);
        lib.reset_siglip2_index_for_test(4, 100);
        // Create a thumbnail sidecar whose wall-clock mtime is far newer than items.modified_at_ms (1000).
        let thumb_path = dir
            .join("Siglip2.library")
            .join("images")
            .join("SIGLIP000001.info")
            .join("photo_thumbnail.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([50, 100, 200, 255]))
            .save(&thumb_path)
            .unwrap();
        let embedder = Arc::new(MockEmbedder::new(
            4,
            vec![("photo_thumbnail.png", vec![1.0, 0.0, 0.0, 0.0])],
            vec![],
        ));
        let conn = open_read_only(&lib.db_path).unwrap();
        let out1 = lib
            .process_siglip2_item_on(&conn, ItemId(1), embedder.as_ref(), 0)
            .unwrap();
        assert_eq!(out1, Siglip2JobOutcome::Indexed { item_id: ItemId(1) });
        let stored_stamp: i64 = conn
            .query_row(
                "SELECT updated_at_ms FROM ai_jobs WHERE item_id = 1 AND job_kind = ?1 AND model_id = ?2",
                rusqlite::params![JOB_KIND, MODEL_ID],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stored_stamp, 1_000,
            "thumbnail mtime must not advance updated_at_ms beyond items.modified_at_ms"
        );

        // Editing the item bumps modified_at_ms to 2000 -> must be detected as stale and re-indexed!
        lib.exec_sql_for_test("UPDATE items SET modified_at_ms = 2000 WHERE id = 1");
        let calls_before = embedder.image_call_count();
        let out2 = lib
            .process_siglip2_item_on(&conn, ItemId(1), embedder.as_ref(), 0)
            .unwrap();
        assert_eq!(out2, Siglip2JobOutcome::Indexed { item_id: ItemId(1) });
        assert_eq!(embedder.image_call_count(), calls_before + 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropping_live_library_stops_siglip2_backfill_worker_promptly() {
        let specs: Vec<(u32, String, &str)> =
            (1..=12u32).map(|i| (i, format!("img{i}"), "png")).collect();
        let spec_refs: Vec<(u32, &str, &str)> =
            specs.iter().map(|(i, n, e)| (*i, n.as_str(), *e)).collect();
        let (lib, dir) = make_siglip2_fixture("worker-drop", &spec_refs);
        lib.reset_siglip2_index_for_test(4, 100);
        let embedder = Arc::new(MockEmbedder::new(4, vec![], vec![]));
        let weak = Arc::downgrade(&lib);
        let emb_clone = Arc::clone(&embedder);
        LiveLibrary::spawn_siglip2_backfill(
            &lib,
            true,
            move || Ok(Arc::clone(&emb_clone) as Arc<dyn Siglip2Embedder>),
            || {},
        );
        // Drop the only strong reference immediately; worker must NOT keep Arc<LiveLibrary> alive.
        drop(lib);
        let deadline = Instant::now() + Duration::from_secs(3);
        while weak.upgrade().is_some() {
            assert!(
                Instant::now() < deadline,
                "siglip2 backfill worker held strong Arc<LiveLibrary> past drop"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
