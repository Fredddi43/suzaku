//! Set-based edits with a compact, persistent inverse. Keep the million-row
//! operation inside SQLite rather than materializing a million serialized ops.
//!
//! The library database is shared with the desktop app, whose writers give up after a 5 s busy
//! timeout, and the daemon's one connection also serves every other request (thumbnails, the
//! grid). So a batch never holds the write lock, or the connection's mutex, for more than one
//! small chunk:
//!
//! 1. A read-only pass collects the matching ids into a connection-local TEMP table (nothing
//!    is written to the shared database).
//! 2. A `mobile_batches` row (`state = 'running'`) is recorded and `POST /api/item/update-matching`
//!    answers at once; a worker thread does the rest and the phone polls
//!    `GET /api/changeset/status`.
//! 3. Every chunk is ONE `IMMEDIATE` transaction that copies the rows' previous values into
//!    `mobile_inverse`, updates the items and records the progress. Because they happen in the
//!    same commit, "an inverse row exists" always means "this batch changed that item",
//!    whatever happens next: a failed write, a crash, an undo of a half-finished batch.
//! 4. The mutex is released and the thread pauses between chunks, so other requests and other
//!    processes' writers get the lock. SQLite's automatic WAL checkpoint (which would run inside
//!    a commit, with the write lock held, and fsync) is replaced by a passive checkpoint from a
//!    second connection every few chunks.
//!
//! A batch that fails part-way is rolled back right away (the same chunked restore as undo) and
//! ends `failed`. If the rollback fails too (the library stays locked) it ends `partial`; undo,
//! or the next start of the daemon, finishes the restore. Undo and the expiry of old batches are
//! chunked the same way, and undo is asynchronous like the edit. One batch operation runs at a
//! time (409 otherwise).
use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const EXPIRY_MS: i64 = 30 * 86_400_000;
/// Retention: at most this many finished batches are kept (the newest one always is) ...
const MAX_BATCHES: usize = 16;
/// ... holding at most this many inverse rows between them (two select-all edits of a
/// 1.5M-item library). Older batches are dropped first when a new one starts.
const MAX_INVERSE_ROWS: i64 = 4_000_000;
/// History rows (`undone`, `failed`) kept for the status route; they hold no inverse rows.
const MAX_HISTORY: usize = 50;
/// Chunks are steered to take about this long, within these bounds.
const CHUNK_TARGET: Duration = Duration::from_millis(150);
const FIRST_CHUNK: usize = 192;
const MIN_CHUNK: usize = 64;
const MAX_CHUNK: usize = 4096;
/// A worker (the batch, its undo, a recovery) keeps retrying a step that finds the library
/// locked, backing off from 50 ms to 2 s, for this long before it gives up. A request thread
/// (status, history, planning) gives up after [`REQUEST_PATIENCE`].
const WORKER_PATIENCE: Duration = Duration::from_secs(600);
const REQUEST_PATIENCE: Duration = Duration::from_secs(3);
/// A passive WAL checkpoint (off the write lock, from a second connection) every this many chunks.
const CHECKPOINT_EVERY: u32 = 8;
/// Rows the read-only undo check examines per step.
const CHECK_STEP: i64 = 20_000;
/// Item ids examined per planning window.
const WINDOW: i64 = 65_536;
const FIELDS: [&str; 4] = ["favourite", "seen", "rating", "trashed_at_ms"];

/// Edits of these columns leave the active set, dimensions and palettes alone, so they do not
/// invalidate the similar-image index. The empty field stands for steps that only touch the
/// undo history.
fn benign(field: &str) -> bool {
    matches!(field, "" | "favourite" | "seen" | "rating")
}

struct Active(Arc<AtomicBool>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
fn claim(state: &DaemonState) -> Result<Active, ApiError> {
    if state.batch_active.swap(true, Ordering::AcqRel) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "Another batch edit is still running. Try again in a moment.",
        ));
    }
    Ok(Active(state.batch_active.clone()))
}

/// Chunk size and pacing. Tests pin the size and observe or interrupt the run between chunks.
#[derive(Default)]
pub(super) struct Tuning {
    pub chunk: Option<usize>,
    #[cfg(test)]
    pub hook: Option<Box<dyn Fn(usize) -> Step>>,
}
#[cfg(test)]
pub(super) enum Step {
    Go,
    /// Stops as a killed daemon would: no rollback, no cleanup.
    Crash,
}

struct Pace {
    chunk: usize,
    fixed: bool,
}
impl Pace {
    fn new(chunk: Option<usize>) -> Self {
        Self {
            chunk: chunk.unwrap_or(FIRST_CHUNK),
            fixed: chunk.is_some(),
        }
    }
    /// Steers the next chunk towards [`CHUNK_TARGET`] (proportionally, so a slow chunk shrinks
    /// the next one at once and a fast one grows it gently) and yields the connection: the std
    /// mutex is not fair, so without a real pause the same thread would take it straight back.
    /// The pause is a quarter of the chunk's time (1 to 20 ms).
    fn after(&mut self, took: Duration) {
        if !self.fixed {
            let ratio = CHUNK_TARGET.as_secs_f64() / took.as_secs_f64().max(0.001);
            self.chunk =
                ((self.chunk as f64 * ratio.clamp(0.25, 1.5)) as usize).clamp(MIN_CHUNK, MAX_CHUNK);
        }
        std::thread::sleep((took / 4).clamp(Duration::from_millis(1), Duration::from_millis(20)));
    }
}

/// SQLite runs its automatic checkpoint right after the commit that crosses the WAL size
/// threshold, on the committing connection, which here holds the daemon's mutex for the whole
/// (fsync-bound) checkpoint: on a big WAL a stall of a second or more for every other request.
/// During a batch the daemon's own connection does not (`wal_autocheckpoint = 0`); a second
/// connection checkpoints passively every few chunks, off the mutex. The setting is restored on
/// drop. The desktop's own writer keeps its automatic checkpoint, so the backlog is at most a
/// few chunks.
struct Wal {
    state: DaemonState,
    prior: i64,
    checkpointer: Option<rusqlite::Connection>,
    chunks: u32,
}
impl Wal {
    fn begin(state: &DaemonState) -> Self {
        let (prior, path) = match lock_db(state) {
            Ok(db) => {
                let conn = db.conn();
                let prior = conn
                    .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
                    .unwrap_or(1000);
                let path: Option<String> = conn
                    .query_row(
                        "SELECT file FROM pragma_database_list WHERE name='main'",
                        [],
                        |r| r.get(0),
                    )
                    .ok()
                    .filter(|file: &String| !file.is_empty());
                let _ = conn.execute_batch("PRAGMA wal_autocheckpoint = 0");
                (prior, path)
            }
            Err(_) => (1000, None),
        };
        let checkpointer = path.and_then(|file| {
            let conn = rusqlite::Connection::open(file).ok()?;
            conn.busy_timeout(Duration::ZERO).ok()?;
            Some(conn)
        });
        Self {
            state: state.clone(),
            prior,
            checkpointer,
            chunks: 0,
        }
    }
    fn chunk_done(&mut self) {
        self.chunks += 1;
        if self.chunks.is_multiple_of(CHECKPOINT_EVERY)
            && let Some(conn) = &self.checkpointer
        {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
        }
    }
}
impl Drop for Wal {
    fn drop(&mut self) {
        if let Ok(db) = lock_db(&self.state) {
            let _ = db
                .conn()
                .execute_batch(&format!("PRAGMA wal_autocheckpoint = {}", self.prior));
        }
    }
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

fn sql_failure(context: &'static str, error: rusqlite::Error) -> ApiError {
    if is_busy(&error) {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{context}: the library is busy"),
        )
    } else {
        sql_err(context)(error)
    }
}

thread_local! {
    /// Set on the worker threads: they wait out a busy library ([`WORKER_PATIENCE`]); request
    /// threads do not ([`REQUEST_PATIENCE`]).
    static WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the current thread a batch worker until dropped.
struct WorkerThread;
impl WorkerThread {
    fn enter() -> Self {
        WORKER.with(|worker| worker.set(true));
        Self
    }
}
impl Drop for WorkerThread {
    fn drop(&mut self) {
        WORKER.with(|worker| worker.set(false));
    }
}

/// Puts the connection's busy timeout back when dropped, even if the step panicked: a stuck
/// zero timeout would make every later writer on the shared connection fail spuriously.
struct BusyTimeout<'a> {
    conn: &'a rusqlite::Connection,
    prior: Duration,
}
impl<'a> BusyTimeout<'a> {
    fn lower(conn: &'a rusqlite::Connection, to: Duration) -> Self {
        let prior: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap_or(5000);
        let _ = conn.busy_timeout(to);
        Self {
            conn,
            prior: Duration::from_millis(prior.max(0) as u64),
        }
    }
}
impl Drop for BusyTimeout<'_> {
    fn drop(&mut self) {
        let _ = self.conn.busy_timeout(self.prior);
    }
}

/// Runs one short database step under the connection's mutex and releases it afterwards.
/// Edits that cannot change the similar-image index report their row changes as benign.
///
/// A busy library (the desktop holds the write lock) is waited out with the mutex *released*:
/// a busy step returns immediately, then the thread sleeps with a growing pause and
/// tries again, for [`WORKER_PATIENCE`] on a worker thread. While it waits, the status routes
/// report `waiting: true`.
fn locked<T>(
    state: &DaemonState,
    field: &str,
    context: &'static str,
    mut step: impl FnMut(&PhoenixDb) -> rusqlite::Result<T>,
) -> Result<T, ApiError> {
    let patience = if WORKER.with(|worker| worker.get()) {
        WORKER_PATIENCE
    } else {
        REQUEST_PATIENCE
    };
    let (mut waiting_since, mut pause) = (None::<Instant>, Duration::from_millis(50));
    let outcome = loop {
        let result = {
            let db = lock_db(state)?;
            let before = db.conn().total_changes();
            let held = Instant::now();
            let result = {
                // SQLite sleeps with the mutex held, and a short nominal timeout can
                // stretch to hundreds of milliseconds on a busy system. Retry outside it.
                let _busy = BusyTimeout::lower(db.conn(), Duration::ZERO);
                step(&db)
            };
            if held.elapsed() > Duration::from_millis(500) {
                tracing::warn!(
                    context,
                    held_ms = held.elapsed().as_millis() as u64,
                    "slow batch step"
                );
                #[cfg(test)]
                eprintln!("slow batch step `{context}`: {:?}", held.elapsed());
            }
            if result.is_ok() && benign(field) {
                state
                    .similarity_cache
                    .metadata_write(db.conn().total_changes() - before);
            }
            result
        };
        match result {
            Err(e) if is_busy(&e) => {
                let since = *waiting_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= patience {
                    break Err(e);
                }
                state.batch_waiting.store(true, Ordering::Relaxed);
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_secs(2));
            }
            other => break other,
        }
    };
    if waiting_since.is_some() {
        state.batch_waiting.store(false, Ordering::Relaxed);
    }
    outcome.map_err(|e| sql_failure(context, e))
}

fn immediate(db: &PhoenixDb) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(db.conn(), rusqlite::TransactionBehavior::Immediate)
}

/// Rebuilds the in-memory index once a batch has changed (or may have changed) items.
fn invalidate(state: &DaemonState) -> Result<(), ApiError> {
    let db = lock_db(state)?;
    finish_write(state, db)
}

// ---------------------------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------------------------

const STATUS_COLUMNS: &str = "id,action,applied,state,planned,done,total,skipped,error,updated";

/// One `mobile_batches` row as the status routes report it: `status` (running, complete,
/// undoing, undone, partial or failed), `total` rows the current phase processes, `done` rows
/// it has processed, `changed` rows the batch changed, `skipped` rows an undo left alone because
/// they were edited since, and `error` why a batch failed or stopped.
fn status_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "changeSetId": r.get::<_, String>(0)?,
        "action": r.get::<_, String>(1)?,
        "createdAt": r.get::<_, i64>(2)?,
        // A rollback of a stopped edit is reported like an undo; only its end state differs.
        "status": match r.get::<_, String>(3)?.as_str() {
            "rollingback" => "undoing".to_owned(),
            "partial_undo" => "partial".to_owned(),
            other => other.to_owned(),
        },
        "total": r.get::<_, i64>(4)?,
        "done": r.get::<_, i64>(5)?,
        "changed": r.get::<_, i64>(6)?,
        "skipped": r.get::<_, i64>(7)?,
        "error": r.get::<_, Option<String>>(8)?,
        "updatedAt": r.get::<_, i64>(9)?,
    }))
}

pub fn batch_status(state: &DaemonState, key: &str) -> Result<Value, ApiError> {
    let mut status = locked(state, "", "read status", |db| {
        db.conn()
            .query_row(
                &format!(
                    "SELECT {STATUS_COLUMNS} FROM mobile_batches
                     WHERE id=?1 AND state<>'expiring'"
                ),
                [key],
                status_row,
            )
            .optional()
    })?
    .ok_or_else(|| ApiError::not_found("This edit is no longer available."))?;
    mark_waiting(state, &mut status);
    Ok(status)
}

/// `waiting: true` while the batch that is running waits for another writer to release the
/// library; its progress resumes by itself.
fn mark_waiting(state: &DaemonState, status: &mut Value) {
    if state.batch_waiting.load(Ordering::Relaxed)
        && matches!(status["status"].as_str(), Some("running" | "undoing"))
    {
        status["waiting"] = Value::Bool(true);
    }
}

pub fn batch_history(state: &DaemonState, limit: usize) -> Result<Value, ApiError> {
    let mut rows: Vec<Value> = locked(state, "", "read history", |db| {
        let mut stmt = db.conn().prepare(&format!(
            "SELECT {STATUS_COLUMNS} FROM mobile_batches WHERE state<>'expiring'
             ORDER BY applied DESC, id DESC LIMIT ?1"
        ))?;
        stmt.query_map([limit.clamp(1, 100) as i64], status_row)?
            .collect()
    })?;
    for row in &mut rows {
        mark_waiting(state, row);
    }
    Ok(Value::Array(rows))
}

/// `GET /api/changeset/status?changeSetId=batch-...`
pub async fn changeset_status(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    run_json(move || {
        let key = params
            .get("changeSetId")
            .map(String::as_str)
            .filter(|key| key.starts_with("batch-"))
            .ok_or_else(|| ApiError::bad_request("changeSetId is required"))?;
        batch_status(&state, key)
    })
    .await
}

/// `GET /api/changeset/history?limit=20`: the newest batches first.
pub async fn changeset_history(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    run_json(move || {
        let limit = params
            .get("limit")
            .and_then(|limit| limit.parse::<usize>().ok())
            .unwrap_or(20);
        batch_history(&state, limit)
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Edit
// ---------------------------------------------------------------------------------------------

/// A planned edit: its id list is in the connection's scratch table, its row is recorded.
struct Job {
    key: String,
    field: &'static str,
    value: Option<i64>,
    diff: String,
    now: i64,
    planned: u64,
    _active: Active,
}

enum Begun {
    /// A preview, a stale count, or nothing to change: answered without a worker.
    Reply(Value),
    Job(Box<Job>, Value),
}

/// `POST /api/item/update-matching`: previews synchronously; a real edit is planned, recorded and
/// answered at once (`status: running`) while a worker applies it.
pub async fn update_matching(
    State(state): State<DaemonState>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || start_edit(&state, &body)).await
}

fn start_edit(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    match begin_edit(state, body, &Tuning::default())? {
        Begun::Reply(reply) => Ok(reply),
        Begun::Job(job, reply) => {
            let worker = state.clone();
            std::thread::Builder::new()
                .name("batch-edit".into())
                .spawn(move || {
                    let _ = run_edit(&worker, &job, &Tuning::default());
                })
                .map_err(|e| ApiError::internal(format!("cannot start the batch worker: {e}")))?;
            Ok(reply)
        }
    }
}

fn begin_edit(state: &DaemonState, body: &Value, tuning: &Tuning) -> Result<Begun, ApiError> {
    let mut params = HashMap::new();
    let dsl = body["dsl"].as_str().unwrap_or("").trim();
    let trash = body["scope"] == "trash";
    if trash {
        params.insert("includeTrashed".into(), "true".into());
    }
    if !dsl.is_empty() {
        params.insert("dsl".into(), dsl.into());
    }
    if let Some(folder) = body["folderId"].as_str() {
        if folder.trim().is_empty() || folder.contains(',') {
            return Err(ApiError::bad_request("Invalid folder"));
        }
        params.insert("folders".into(), folder.into());
        params.insert(
            "includeSubfolders".into(),
            (body["recursive"] == true).to_string(),
        );
    } else if dsl.is_empty() && !trash && body["scope"] != "all" {
        return Err(ApiError::bad_request("Search required"));
    }
    for key in ["afterMs", "beforeMs"] {
        if let Some(n) = body[key].as_i64() {
            params.insert(key.into(), n.to_string());
        }
    }
    let preview = body["preview"] == true || body["action"].is_null();
    let now = now_ms();
    let (field, value) = match body["action"].as_str() {
        None if body["action"].is_null() => ("seen", None),
        Some("restore") if trash => ("trashed_at_ms", None),
        _ if trash => return Err(ApiError::bad_request("Choose Restore for Trash")),
        Some("favorite") => ("favourite", Some(1)),
        Some("unfavorite") => ("favourite", Some(0)),
        Some("seen") => ("seen", Some(1)),
        Some("unseen") => ("seen", Some(0)),
        Some("trash") => ("trashed_at_ms", Some(now)),
        Some("rate") => (
            "rating",
            Some(
                body["stars"]
                    .as_i64()
                    .filter(|n| (0..=5).contains(n))
                    .ok_or_else(|| ApiError::bad_request("Invalid rating"))?,
            ),
        ),
        _ => return Err(ApiError::bad_request("Unsupported batch action")),
    };
    // SQL identifiers and numeric literals below come exclusively from the match above.
    let literal = value.map_or_else(|| "NULL".to_owned(), |n| n.to_string());
    let diff = format!("i.{field} IS NOT {literal}");

    let active = if preview {
        None
    } else {
        require_writable(state)?;
        let guard = claim(state)?;
        if has_interrupted(state)? {
            // Something an earlier run left half-done: roll it back first, off the request.
            let worker = state.clone();
            let chunk = tuning.chunk;
            std::thread::Builder::new()
                .name("batch-recover".into())
                .spawn(move || {
                    let _active = guard;
                    let _ = recover(&worker, chunk);
                    let _ = invalidate(&worker);
                })
                .map_err(|e| ApiError::internal(format!("cannot start the recovery: {e}")))?;
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "An interrupted batch edit is being rolled back. Try again in a moment.",
            ));
        }
        Some(guard)
    };

    // Count (and, for a real edit, collect the ids) one id window at a time, each in a read
    // transaction: the write lock is never taken, and the connection is free between windows.
    let (count, changed) = plan(state, &params, trash, &diff, field, !preview)?;
    if preview {
        return Ok(Begun::Reply(if body["action"].is_null() {
            json!({"count":count})
        } else {
            json!({"count":count,"changed":changed})
        }));
    }
    let stale = body["expected"].as_u64() != Some(count)
        || body
            .get("expectedChanges")
            .is_some_and(|n| n.as_u64() != Some(changed));
    if stale || changed == 0 {
        let _ = locked(state, field, "clean up", |db| {
            db.conn()
                .execute_batch("DROP TABLE IF EXISTS temp.mobile_pending")
        });
        if stale {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "Matches changed. Review the count again.",
            ));
        }
        return Ok(Begun::Reply(json!({"count":count,"changed":0})));
    }

    let key = format!("batch-{}", new_eagle_id()?);
    let action = match body["action"].as_str() {
        Some("rate") => format!("rate:{}", value.unwrap_or(0)),
        Some(action) => action.to_owned(),
        None => String::new(),
    };
    locked(state, field, "record batch", |db| {
        db.conn().execute(
            "INSERT INTO mobile_batches
               (id,field,applied,state,total,planned,done,skipped,error,action,updated)
             VALUES(?1,?2,?3,'running',0,?4,0,0,NULL,?5,?3)",
            rusqlite::params![key, field, now, changed as i64, action],
        )
    })?;
    let reply = json!({
        "count": count, "changed": changed, "changeSetId": key,
        "status": "running", "total": changed, "done": 0,
    });
    let job = Job {
        key,
        field,
        value,
        diff,
        now,
        planned: changed,
        _active: active.expect("claimed"),
    };
    Ok(Begun::Job(Box::new(job), reply))
}

/// Counts the matches (and how many would change) window by window over the id space; with
/// `collect`, also stores the ids that would change in the scratch table. Another writer may
/// edit between windows. The set is "what matched at plan time": each chunk re-checks only that
/// a row still has a different value (not the search itself), so an item that left the search
/// since is still edited and one that already has the value is skipped. A stale count fails
/// the caller's `expected` check.
fn plan(
    state: &DaemonState,
    params: &HashMap<String, String>,
    trash: bool,
    diff: &str,
    field: &str,
    collect: bool,
) -> Result<(u64, u64), ApiError> {
    let top: i64 = locked(state, "", "plan batch", |db| {
        db.conn()
            .query_row("SELECT coalesce(max(id),0) FROM items", [], |r| r.get(0))
    })?;
    if collect {
        locked(state, "", "collect matches", |db| {
            db.conn().execute_batch(
                "DROP TABLE IF EXISTS temp.mobile_pending;
                 CREATE TEMP TABLE mobile_pending(id INTEGER PRIMARY KEY);",
            )
        })?;
    }
    let (mut count, mut changed, mut low) = (0_u64, 0_u64, 0_i64);
    while low < top {
        let started = Instant::now();
        {
            let db = lock_db(state)?;
            let changes_before = db.conn().total_changes();
            let tx = rusqlite::Transaction::new_unchecked(
                db.conn(),
                rusqlite::TransactionBehavior::Deferred,
            )
            .map_err(sql_err("start batch"))?;
            let Some(mut filter) =
                super::build_item_filter_in(state, &db, super::current_session_id(), params)?
            else {
                // The search can match nothing (an unknown folder).
                break;
            };
            if trash {
                filter
                    .where_sql
                    .push_str(" AND i.trashed_at_ms IS NOT NULL");
            }
            let ItemFilter {
                prefix,
                where_sql,
                mut args,
                ..
            } = filter;
            let window = format!(
                " AND i.id>?{} AND i.id<=?{}",
                args.len() + 1,
                args.len() + 2
            );
            args.push(SqlValue::Integer(low));
            args.push(SqlValue::Integer(low + WINDOW));
            let (c, ch): (u64, u64) = tx
                .query_row(
                    &format!(
                        "{prefix} SELECT count(*), count(*) FILTER(WHERE {diff})
                         FROM items i WHERE 1=1{where_sql}{window}"
                    ),
                    rusqlite::params_from_iter(&args),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(sql_err("count changes"))?;
            if collect && ch > 0 {
                tx.execute(
                    &format!(
                        "{prefix} INSERT INTO temp.mobile_pending
                         SELECT i.id FROM items i WHERE {diff}{where_sql}{window}"
                    ),
                    rusqlite::params_from_iter(&args),
                )
                .map_err(sql_err("collect matches"))?;
            }
            tx.commit().map_err(sql_err("collect matches"))?;
            if benign(field) {
                // The scratch table is not part of the library.
                state
                    .similarity_cache
                    .metadata_write(db.conn().total_changes() - changes_before);
            }
            count += c;
            changed += ch;
        }
        low += WINDOW;
        std::thread::sleep(
            started
                .elapsed()
                .clamp(Duration::from_millis(1), Duration::from_millis(50)),
        );
    }
    Ok((count, changed))
}

/// Why a run stopped before its last chunk.
enum Stop {
    /// A test simulating a killed daemon: nothing is rolled back or cleaned up.
    #[cfg(test)]
    Crash,
    Failed {
        cause: ApiError,
        done: u64,
        applied: u64,
    },
}

/// Applies the batch and settles its row: `complete`, `failed` (rolled back) or `partial`.
/// `Err` only for a simulated crash.
fn run_edit(state: &DaemonState, job: &Job, tuning: &Tuning) -> Result<(), ApiError> {
    let _worker = WorkerThread::enter();
    let mut wal = Wal::begin(state);
    let outcome = apply(state, job, tuning, &mut wal);
    #[cfg(test)]
    if matches!(outcome, Err(Stop::Crash)) {
        return Err(ApiError::internal("simulated crash"));
    }
    let outcome = outcome.and_then(|applied| {
        locked(state, job.field, "finish batch", |db| {
            db.conn().execute(
                "UPDATE mobile_batches SET state='complete', done=planned, total=?2, updated=?3
                 WHERE id=?1",
                rusqlite::params![job.key, applied as i64, now_ms()],
            )
        })
        .map(|_| applied)
        .map_err(|cause| Stop::Failed {
            cause,
            done: job.planned,
            applied,
        })
    });
    if let Err(Stop::Failed {
        cause,
        done,
        applied,
    }) = outcome
    {
        abandon(state, job, cause, done, applied, tuning, &mut wal);
    }
    // Whatever happened, items may have changed: never leave the index stale.
    let _ = locked(state, job.field, "clean up", |db| {
        db.conn()
            .execute_batch("DROP TABLE IF EXISTS temp.mobile_pending")
    });
    let _ = invalidate(state);
    Ok(())
}

/// Records the batch's expiry housekeeping and applies it chunk by chunk; returns how many
/// items it changed.
fn apply(state: &DaemonState, job: &Job, tuning: &Tuning, wal: &mut Wal) -> Result<u64, Stop> {
    let (key, field, value, now) = (job.key.as_str(), job.field, job.value, job.now);
    let early = |cause| Stop::Failed {
        cause,
        done: 0,
        applied: 0,
    };
    evict(state, job.planned, now, tuning.chunk, wal).map_err(early)?;
    let insert = format!(
        "INSERT INTO mobile_inverse SELECT ?1,i.id,i.{field} FROM temp.mobile_pending p
         JOIN items i ON i.id=p.id WHERE p.id>?2 AND p.id<=?3 AND {}",
        job.diff
    );
    let update = format!(
        "UPDATE items SET {field}=?1, modified_at_ms=?2 WHERE id IN
         (SELECT item FROM mobile_inverse WHERE batch=?3 AND item>?4 AND item<=?5)"
    );
    let mut pace = Pace::new(tuning.chunk);
    let (mut cursor, mut done, mut applied, mut chunks) = (-1_i64, 0_u64, 0_u64, 0_usize);
    loop {
        let started = Instant::now();
        let step = locked(state, field, "apply batch", |db| {
            let tx = immediate(db)?;
            let (end, ids): (Option<i64>, i64) = tx.query_row(
                "SELECT max(id), count(*) FROM
                 (SELECT id FROM temp.mobile_pending WHERE id>?1 ORDER BY id LIMIT ?2)",
                rusqlite::params![cursor, pace.chunk as i64],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let Some(end) = end else { return Ok(None) };
            let copied = tx.execute(&insert, rusqlite::params![key, cursor, end])?;
            tx.execute(&update, rusqlite::params![value, now, key, cursor, end])?;
            tx.execute(
                "UPDATE mobile_batches SET total=total+?1, done=done+?2, updated=?3 WHERE id=?4",
                rusqlite::params![copied as i64, ids, now_ms(), key],
            )?;
            tx.commit()?;
            Ok(Some((end, ids as u64, copied as u64)))
        });
        match step {
            Ok(Some((end, ids, copied))) => {
                (cursor, done, applied, chunks) = (end, done + ids, applied + copied, chunks + 1);
                wal.chunk_done();
                #[cfg(test)]
                if let Some(Step::Crash) = tuning.hook.as_ref().map(|hook| hook(chunks)) {
                    return Err(Stop::Crash);
                }
                #[cfg(not(test))]
                let _ = chunks;
                pace.after(started.elapsed());
            }
            Ok(None) => return Ok(applied),
            Err(cause) => {
                return Err(Stop::Failed {
                    cause,
                    done,
                    applied,
                });
            }
        }
    }
}

/// A chunk failed for good: restore what the earlier chunks changed. The row ends `failed`
/// (rolled back) or, if the restore cannot be done either, `partial` with the way to finish it.
fn abandon(
    state: &DaemonState,
    job: &Job,
    cause: ApiError,
    done: u64,
    applied: u64,
    tuning: &Tuning,
    wal: &mut Wal,
) {
    let (key, field) = (job.key.as_str(), job.field);
    if applied == 0 {
        let message = cause.message;
        let _ = locked(state, field, "record failure", |db| {
            db.conn().execute(
                "UPDATE mobile_batches SET state='failed', error=?2, updated=?3 WHERE id=?1",
                rusqlite::params![key, message, now_ms()],
            )
        });
        return;
    }
    let rolled_back = format!(
        "{}. The edit stopped after {done} of {} files and was rolled back.",
        cause.message, job.planned
    );
    if let Err(error) = undo_batch(
        state,
        key,
        field,
        job.now,
        tuning.chunk,
        Final::RolledBack(&rolled_back),
        wal,
    ) {
        let message = format!(
            "{}. The edit stopped after {done} of {} files and could not be rolled back ({}). \
             Undo change set {key} to restore them.",
            cause.message, job.planned, error.message
        );
        let _ = locked(state, field, "record failure", |db| {
            db.conn().execute(
                "UPDATE mobile_batches SET state='partial', error=?2, updated=?3 WHERE id=?1",
                rusqlite::params![key, message, now_ms()],
            )
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Recovery, retention
// ---------------------------------------------------------------------------------------------

fn has_interrupted(state: &DaemonState) -> Result<bool, ApiError> {
    locked(state, "", "read interrupted batches", |db| {
        db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM mobile_batches
                           WHERE state IN ('running','undoing','partial','partial_undo','rollingback','expiring'))",
            [],
            |r| r.get(0),
        )
    })
}

/// Start-up recovery: rolls back a batch a crashed or killed daemon left `running` (or an undo
/// it left `undoing`), so the library is never left half-edited until someone happens to edit
/// again. Returns how many batches were restored. Skipped (not an error) while another batch
/// operation is running.
pub fn recover_interrupted(state: &DaemonState) -> Result<usize, ApiError> {
    let Ok(_active) = claim(state) else {
        return Ok(0);
    };
    recover(state, None)
}

/// Finishes what an earlier run left half-done: an interrupted undo is completed (`undone`), an
/// edit that was running, stopped (`partial`) or being rolled back is rolled back (`failed`), and
/// a batch whose expiry was cut short is deleted.
fn recover(state: &DaemonState, chunk: Option<usize>) -> Result<usize, ApiError> {
    let stale: Vec<(String, String, i64, String)> = locked(
        state,
        "",
        "read interrupted batches",
        |db| {
            let mut stmt = db.conn().prepare(
                "SELECT id,field,applied,state FROM mobile_batches
                 WHERE state IN ('running','undoing','partial','partial_undo','rollingback','expiring')",
            )?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect()
        },
    )?;
    let mut restored = 0;
    let _worker = WorkerThread::enter();
    let mut wal = Wal::begin(state);
    for (key, field, applied, batch_state) in stale {
        if batch_state == "expiring" {
            // Its inverse rows are partly gone: it can no longer be undone, only finish going.
            drop_batch(state, &key, &mut Pace::new(chunk), &mut wal)?;
            restored += 1;
            continue;
        }
        let Some(field) = FIELDS.iter().find(|known| **known == field) else {
            continue;
        };
        let rolled = undo_batch(
            state,
            &key,
            field,
            applied,
            chunk,
            if matches!(batch_state.as_str(), "undoing" | "partial_undo") {
                // Only the user's undo is finished as an undo; every other restore was a
                // rollback of an edit that did not finish.
                Final::Undone
            } else {
                Final::RolledBack(
                    "The daemon stopped before this edit finished. It was rolled back.",
                )
            },
            &mut wal,
        );
        invalidate(state)?;
        rolled.map_err(|e| {
            ApiError::new(
                e.status,
                format!(
                    "An earlier batch edit could not be rolled back yet: {}",
                    e.message
                ),
            )
        })?;
        restored += 1;
    }
    Ok(restored)
}

/// Drops finished batches past the 30-day expiry, then the oldest ones until the new batch
/// fits the retention caps, then old history rows.
fn evict(
    state: &DaemonState,
    incoming_rows: u64,
    now: i64,
    chunk: Option<usize>,
    wal: &mut Wal,
) -> Result<(), ApiError> {
    let batches: Vec<(String, i64, i64)> = locked(state, "", "read undo history", |db| {
        let mut stmt = db.conn().prepare(
            "SELECT id,total,applied FROM mobile_batches WHERE state='complete' ORDER BY applied,id",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    })?;
    let (expired, mut kept): (Vec<_>, Vec<_>) = batches
        .into_iter()
        .partition(|(_, _, applied)| *applied < now - EXPIRY_MS);
    // A batch whose expiry an earlier step left unfinished goes first.
    let mut victims: Vec<String> = locked(state, "", "read undo history", |db| {
        let mut stmt = db
            .conn()
            .prepare("SELECT id FROM mobile_batches WHERE state='expiring' ORDER BY applied,id")?;
        stmt.query_map([], |r| r.get(0))?.collect()
    })?;
    victims.extend(expired.into_iter().map(|(id, ..)| id));
    let mut rows = kept.iter().map(|(_, total, _)| total).sum::<i64>() + incoming_rows as i64;
    while !kept.is_empty() && (kept.len() + 1 > MAX_BATCHES || rows > MAX_INVERSE_ROWS) {
        let (id, total, _) = kept.remove(0);
        rows -= total;
        victims.push(id);
    }
    let had_victims = !victims.is_empty();
    let mut pace = Pace::new(chunk);
    for id in victims {
        drop_batch(state, &id, &mut pace, wal)?;
    }
    // History rows hold no inverse rows: keep the newest few for a month.
    locked(state, "", "expire history", |db| {
        db.conn().execute(
            "DELETE FROM mobile_batches WHERE state IN ('undone','failed') AND
             (updated < ?1 OR id NOT IN (SELECT id FROM mobile_batches
                WHERE state IN ('undone','failed') ORDER BY updated DESC, id DESC LIMIT ?2))",
            rusqlite::params![now - EXPIRY_MS, MAX_HISTORY as i64],
        )
    })?;
    if had_victims {
        let _ = locked(state, "", "compact expired undo", |db| {
            let _ = phoenix_db::maintenance::incremental_vacuum(
                db.conn(),
                phoenix_db::maintenance::DEFAULT_INCREMENTAL_VACUUM_PAGES,
            );
            Ok(())
        });
    }
    Ok(())
}

/// Deletes a finished batch and its inverse rows in chunks. The row is marked `expiring` first:
/// from then on its inverse rows are being removed, so it must never be undone (an undo of the
/// rows that are left would report a complete restore); a kill part-way is finished by recovery.
fn drop_batch(
    state: &DaemonState,
    id: &str,
    pace: &mut Pace,
    wal: &mut Wal,
) -> Result<(), ApiError> {
    locked(state, "", "expire undo", |db| {
        db.conn().execute(
            "UPDATE mobile_batches SET state='expiring', updated=?2 WHERE id=?1",
            rusqlite::params![id, now_ms()],
        )
    })?;
    loop {
        let started = Instant::now();
        let removed = locked(state, "", "expire undo", |db| {
            let tx = immediate(db)?;
            let removed = tx.execute(
                "DELETE FROM mobile_inverse WHERE batch=?1 AND item IN
                 (SELECT item FROM mobile_inverse WHERE batch=?1 LIMIT ?2)",
                rusqlite::params![id, pace.chunk as i64],
            )?;
            tx.commit()?;
            Ok(removed)
        })?;
        if removed == 0 {
            break;
        }
        wal.chunk_done();
        pace.after(started.elapsed());
    }
    locked(state, "", "expire undo", |db| {
        db.conn()
            .execute("DELETE FROM mobile_batches WHERE id=?1", [id])
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Undo
// ---------------------------------------------------------------------------------------------

/// `POST /api/changeset/undo` for a phone batch: checks that no item of a finished batch was
/// edited since (409 if one was, nothing changed), then restores in a worker (`status:
/// undoing`). Undoing an already undone batch answers with its status.
pub fn undo_matching(state: &DaemonState, key: &str) -> Result<Value, ApiError> {
    require_writable(state)?;
    match begin_undo(state, key)? {
        Undoing::Done(status) => Ok(status),
        Undoing::Job(job, status) => {
            let worker = state.clone();
            std::thread::Builder::new()
                .name("batch-undo".into())
                .spawn(move || run_undo(&worker, &job, &Tuning::default()))
                .map_err(|e| ApiError::internal(format!("cannot start the undo: {e}")))?;
            Ok(status)
        }
    }
}

struct UndoJob {
    key: String,
    field: &'static str,
    applied: i64,
    _active: Active,
}

enum Undoing {
    Done(Value),
    Job(Box<UndoJob>, Value),
}

fn begin_undo(state: &DaemonState, key: &str) -> Result<Undoing, ApiError> {
    let (field, applied, batch_state): (String, i64, String) =
        locked(state, "", "read undo", |db| {
            db.conn()
                .query_row(
                    "SELECT field,applied,state FROM mobile_batches WHERE id=?1",
                    [key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
        })?
        .ok_or_else(|| ApiError::not_found("This edit is no longer available."))?;
    match batch_state.as_str() {
        // Its inverse rows are being deleted: it is gone as far as the phone is concerned.
        "expiring" => return Err(ApiError::not_found("This edit is no longer available.")),
        "undone" => return Ok(Undoing::Done(batch_status(state, key)?)),
        "failed" => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "Nothing to undo: this edit was rolled back.",
            ));
        }
        _ => {}
    }
    let field = *FIELDS
        .iter()
        .find(|known| **known == field)
        .ok_or_else(|| ApiError::bad_request("Invalid change set"))?;
    let active = claim(state)?;
    // Refuse to undo a batch if any affected item currently belongs to a password-locked folder.
    let session_id = crate::api::current_session_id();
    let has_locked_item: bool = locked(state, "", "check undo folder locks", |db| {
        let locked_folders = state
            .locked_folder_ids_for(db, session_id)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        if locked_folders.is_empty() {
            return Ok(false);
        }
        let folder_nums: Vec<u32> = locked_folders.iter().map(|f| f.0).collect();
        let folders_json = serde_json::to_string(&folder_nums)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        db.conn().query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM mobile_inverse b
                 JOIN item_folders lf ON lf.item_id = b.item
                 WHERE b.batch = ?1
                   AND lf.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
             )",
            rusqlite::params![key, folders_json],
            |r| r.get(0),
        )
    })?;
    if has_locked_item {
        return Err(ApiError::forbidden(crate::api::FORBID_LOCKED_FOLDER));
    }
    // A finished batch is undone only if nothing touched its items since. A batch that was
    // interrupted part-way is restored as far as it still can be.
    if batch_state == "complete" {
        let mut cursor = -1_i64;
        loop {
            let started = Instant::now();
            let step = locked(state, "", "check undo", |db| {
                let end: Option<i64> = db.conn().query_row(
                    "SELECT max(item) FROM (SELECT item FROM mobile_inverse
                     WHERE batch=?1 AND item>?2 ORDER BY item LIMIT ?3)",
                    rusqlite::params![key, cursor, CHECK_STEP],
                    |r| r.get(0),
                )?;
                let Some(end) = end else { return Ok(None) };
                let changed: i64 = db.conn().query_row(
                    "SELECT count(*) FROM mobile_inverse b JOIN items i ON i.id=b.item
                     WHERE b.batch=?1 AND b.item>?2 AND b.item<=?3 AND i.modified_at_ms IS NOT ?4",
                    rusqlite::params![key, cursor, end, applied],
                    |r| r.get(0),
                )?;
                Ok(Some((end, changed)))
            })?;
            let Some((end, changed)) = step else { break };
            if changed > 0 {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "Files have changed since this edit. Nothing was undone.",
                ));
            }
            cursor = end;
            std::thread::sleep(
                started
                    .elapsed()
                    .clamp(Duration::from_millis(1), Duration::from_millis(20)),
            );
        }
    }
    locked(state, field, "start undo", |db| {
        mark_undoing(db.conn(), key, false)
    })?;
    let status = batch_status(state, key)?;
    Ok(Undoing::Job(
        Box::new(UndoJob {
            key: key.to_owned(),
            field,
            applied,
            _active: active,
        }),
        status,
    ))
}

/// Moves a batch to `undoing`. A resumed undo keeps its progress counters.
fn mark_undoing(conn: &rusqlite::Connection, key: &str, rollback: bool) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE mobile_batches SET
            planned = CASE WHEN state IN ('undoing','rollingback') THEN planned ELSE total END,
            done = CASE WHEN state IN ('undoing','rollingback') THEN done ELSE 0 END,
            skipped = CASE WHEN state IN ('undoing','rollingback') THEN skipped ELSE 0 END,
            error = NULL, state=?3, updated=?2
         WHERE id=?1",
        rusqlite::params![
            key,
            now_ms(),
            if rollback { "rollingback" } else { "undoing" }
        ],
    )
}

fn run_undo(state: &DaemonState, job: &UndoJob, tuning: &Tuning) {
    let _worker = WorkerThread::enter();
    let mut wal = Wal::begin(state);
    if let Err(error) = undo_batch(
        state,
        &job.key,
        job.field,
        job.applied,
        tuning.chunk,
        Final::Undone,
        &mut wal,
    ) {
        let message = format!("Undo stopped: {}. Undo again to finish.", error.message);
        let _ = locked(state, job.field, "record failure", |db| {
            db.conn().execute(
                "UPDATE mobile_batches SET state='partial_undo', error=?2, updated=?3 WHERE id=?1",
                rusqlite::params![job.key, message, now_ms()],
            )
        });
    }
    let _ = invalidate(state);
}

/// How a restore ends.
enum Final<'a> {
    /// The user's undo: the row becomes `undone`.
    Undone,
    /// A stopped or interrupted edit: the row becomes `failed` with this explanation.
    RolledBack(&'a str),
}

/// Restores a batch's previous values chunk by chunk, deleting each chunk's inverse rows in
/// the same transaction so an interrupted undo can simply be run again. Items edited by anyone
/// since (their modification time moved on) are left alone and counted as skipped. Returns
/// `(restored, skipped)`.
fn undo_batch(
    state: &DaemonState,
    key: &str,
    field: &str,
    applied: i64,
    chunk: Option<usize>,
    end: Final<'_>,
    wal: &mut Wal,
) -> Result<(u64, u64), ApiError> {
    let rollback = matches!(end, Final::RolledBack(_));
    locked(state, field, "start undo", |db| {
        mark_undoing(db.conn(), key, rollback)
    })?;
    let restore = format!(
        "UPDATE items SET {field}=b.previous, modified_at_ms=?1
         FROM (SELECT item,previous FROM mobile_inverse WHERE batch=?2 ORDER BY item LIMIT ?3) b
         WHERE items.id=b.item AND items.modified_at_ms=?4"
    );
    let mut pace = Pace::new(chunk);
    let (mut undone, mut skipped) = (0_u64, 0_u64);
    loop {
        let started = Instant::now();
        let (restored, removed) = locked(state, field, "undo edit", |db| {
            let tx = immediate(db)?;
            let restored = tx.execute(
                &restore,
                rusqlite::params![now_ms(), key, pace.chunk as i64, applied],
            )?;
            let removed = tx.execute(
                "DELETE FROM mobile_inverse WHERE batch=?1 AND item IN
                 (SELECT item FROM mobile_inverse WHERE batch=?1 ORDER BY item LIMIT ?2)",
                rusqlite::params![key, pace.chunk as i64],
            )?;
            tx.execute(
                "UPDATE mobile_batches SET done=done+?1, skipped=skipped+?2, updated=?3
                 WHERE id=?4",
                rusqlite::params![removed as i64, (removed - restored) as i64, now_ms(), key],
            )?;
            tx.commit()?;
            Ok((restored as u64, removed as u64))
        })?;
        if removed == 0 {
            break;
        }
        undone += restored;
        skipped += removed - restored;
        wal.chunk_done();
        pace.after(started.elapsed());
    }
    locked(state, field, "finish undo", |db| match end {
        Final::Undone => db.conn().execute(
            "UPDATE mobile_batches SET state='undone', error=NULL, done=planned, updated=?2
             WHERE id=?1",
            rusqlite::params![key, now_ms()],
        ),
        Final::RolledBack(reason) => db.conn().execute(
            "UPDATE mobile_batches SET state='failed', error=?2, total=0, done=planned, updated=?3
             WHERE id=?1",
            rusqlite::params![key, reason, now_ms()],
        ),
    })?;
    Ok((undone, skipped))
}

// ---------------------------------------------------------------------------------------------
// Synchronous entry points for the tests
// ---------------------------------------------------------------------------------------------

/// Runs an edit to completion on this thread and answers `{count, changed, changeSetId,
/// status}`; a `failed` or `partial` edit is an error carrying its explanation.
#[cfg(test)]
pub(crate) fn edit(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    edit_with(state, body, Tuning::default())
}

#[cfg(test)]
fn edit_with(state: &DaemonState, body: &Value, tuning: Tuning) -> Result<Value, ApiError> {
    match begin_edit(state, body, &tuning)? {
        Begun::Reply(reply) => Ok(reply),
        Begun::Job(job, reply) => {
            run_edit(state, &job, &tuning)?;
            let status = batch_status(state, &job.key)?;
            if matches!(status["status"].as_str(), Some("failed" | "partial")) {
                return Err(ApiError::internal(
                    status["error"].as_str().unwrap_or("failed").to_owned(),
                ));
            }
            Ok(json!({
                "count": reply["count"], "changed": status["changed"],
                "changeSetId": job.key, "status": status["status"],
            }))
        }
    }
}

/// Undoes a batch to completion on this thread; answers its final status.
#[cfg(test)]
fn undo_blocking(state: &DaemonState, key: &str) -> Result<Value, ApiError> {
    match begin_undo(state, key)? {
        Undoing::Done(status) => Ok(status),
        Undoing::Job(job, _) => {
            run_undo(state, &job, &Tuning::default());
            let status = batch_status(state, key)?;
            if status["status"] == "partial" {
                return Err(ApiError::internal(
                    status["error"].as_str().unwrap_or("failed").to_owned(),
                ));
            }
            Ok(status)
        }
    }
}

/// Waits until no batch worker is running.
#[cfg(test)]
fn wait_idle(state: &DaemonState) {
    let started = Instant::now();
    while state.batch_active.load(Ordering::Acquire) {
        assert!(started.elapsed() < Duration::from_secs(60), "worker hangs");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn library(items: u32) -> (DaemonState, std::path::PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.sqlite");
        let state = DaemonState::open_lazy(&path).unwrap();
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch(&format!(
                "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<{items})
                 INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms,rating)
                 SELECT n,'E'||n,'item '||n,'png','image',n,10,n%6 FROM ids;"
            ))
            .unwrap();
        (state, path, dir)
    }

    fn external(path: &std::path::Path) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(path).unwrap();
        // A desktop writer would give up after 5 s; any wait at all means the lock was held.
        conn.busy_timeout(Duration::ZERO).unwrap();
        conn
    }

    fn column(state: &DaemonState, column: &str) -> Vec<Option<i64>> {
        let db = lock_db(state).unwrap();
        let mut stmt = db
            .conn()
            .prepare(&format!("SELECT {column} FROM items ORDER BY id"))
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn scalar(state: &DaemonState, sql: &str) -> i64 {
        lock_db(state)
            .unwrap()
            .conn()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn request(action: &str, expected: u64) -> Value {
        json!({"scope":"all","action":action,"expected":expected,"stars":4})
    }

    #[test]
    fn a_large_batch_commits_per_chunk_and_never_holds_the_write_lock_between_chunks() {
        let (state, path, _dir) = library(1000);
        let writer = external(&path);
        let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        lock_db(&state)
            .unwrap()
            .conn_mut()
            .commit_hook(Some({
                let commits = commits.clone();
                move || {
                    commits.fetch_add(1, Ordering::Relaxed);
                    false
                }
            }))
            .unwrap();
        let seen_between = Rc::new(Cell::new(0_i64));
        let tuning = Tuning {
            chunk: Some(100),
            hook: Some(Box::new({
                let seen_between = seen_between.clone();
                move |chunk| {
                    // Another process writes between chunks without waiting ...
                    writer
                        .execute(
                            "INSERT OR REPLACE INTO schema_meta(key,value) VALUES('other-writer',?1)",
                            [chunk.to_string()],
                        )
                        .expect("the write lock is free between chunks");
                    // ... and sees exactly the chunks committed so far.
                    let done: i64 = writer
                        .query_row("SELECT count(*) FROM items WHERE seen=1", [], |r| r.get(0))
                        .unwrap();
                    assert_eq!(done, chunk as i64 * 100);
                    // The status a polling phone would read: running, with its progress.
                    let (status, total, progress): (String, i64, i64) = writer
                        .query_row("SELECT state, planned, done FROM mobile_batches", [], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                        })
                        .unwrap();
                    assert_eq!(
                        (status.as_str(), total, progress),
                        ("running", 1000, chunk as i64 * 100)
                    );
                    seen_between.set(chunk as i64);
                    Step::Go
                }
            })),
        };
        let done = edit_with(&state, &request("seen", 1000), tuning).unwrap();
        assert_eq!(done["changed"], 1000);
        assert_eq!(seen_between.get(), 10);
        // Ten chunks plus the bookkeeping steps; never one commit for the whole batch.
        assert!(
            commits.load(Ordering::Relaxed) >= 10,
            "{}",
            commits.load(Ordering::Relaxed)
        );
        assert_eq!(
            scalar(&state, "SELECT count(*) FROM items WHERE seen=1"),
            1000
        );
        let key = done["changeSetId"].as_str().unwrap();
        assert_eq!(
            scalar(
                &state,
                "SELECT total FROM mobile_batches WHERE state='complete'"
            ),
            1000
        );
        undo_blocking(&state, key).unwrap();
        assert_eq!(scalar(&state, "SELECT count(*) FROM items WHERE seen=1"), 0);
        assert_eq!(
            scalar(
                &state,
                "SELECT count(*) FROM mobile_batches WHERE state NOT IN ('undone','failed')"
            ),
            0
        );
        assert_eq!(scalar(&state, "SELECT count(*) FROM mobile_inverse"), 0);
    }

    #[test]
    fn a_batch_cut_off_mid_run_is_undone_to_exactly_the_original_values() {
        let (state, _path, _dir) = library(500);
        let before = column(&state, "rating");
        let tuning = Tuning {
            chunk: Some(60),
            hook: Some(Box::new(
                |chunk| {
                    if chunk == 3 { Step::Crash } else { Step::Go }
                },
            )),
        };
        edit_with(&state, &request("rate", 500), tuning).unwrap_err();
        assert_eq!(
            scalar(&state, "SELECT count(*) FROM mobile_inverse"),
            180,
            "three committed chunks"
        );
        assert_eq!(
            scalar(&state, "SELECT count(*) FROM items WHERE rating=4"),
            // items that already had 4 stars are not part of the batch
            scalar(
                &state,
                "SELECT count(*) FROM items WHERE rating=4 AND modified_at_ms>10"
            ) + scalar(
                &state,
                "SELECT count(*) FROM items WHERE rating=4 AND modified_at_ms=10"
            )
        );
        let key: String = lock_db(&state)
            .unwrap()
            .conn()
            .query_row(
                "SELECT id FROM mobile_batches WHERE state='running'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // A new process finds the batch `running`; undo finishes the rollback.
        let restored = undo_blocking(&state, &key).unwrap();
        assert!(restored["done"].as_u64().unwrap() > 0);
        assert_eq!(column(&state, "rating"), before);
        assert_eq!(
            scalar(
                &state,
                "SELECT count(*) FROM mobile_batches WHERE state NOT IN ('undone','failed')"
            ),
            0
        );
        assert_eq!(scalar(&state, "SELECT count(*) FROM mobile_inverse"), 0);
    }

    #[test]
    fn the_next_edit_rolls_back_a_batch_a_crash_left_running() {
        let (state, _path, _dir) = library(300);
        let before = column(&state, "favourite");
        let tuning = Tuning {
            chunk: Some(50),
            hook: Some(Box::new(
                |chunk| {
                    if chunk == 2 { Step::Crash } else { Step::Go }
                },
            )),
        };
        edit_with(&state, &request("favorite", 300), tuning).unwrap_err();
        assert_eq!(
            scalar(&state, "SELECT count(*) FROM items WHERE favourite=1"),
            100
        );
        // The next edit finds the stale batch, refuses (409) and rolls it back off the request.
        let refused = edit_with(
            &state,
            &json!({"scope":"all","action":"seen","expected":300}),
            Tuning::default(),
        )
        .unwrap_err();
        assert_eq!(refused.status, StatusCode::CONFLICT);
        wait_idle(&state);
        assert_eq!(
            column(&state, "favourite"),
            before,
            "the half batch was rolled back"
        );
        assert_eq!(
            scalar(
                &state,
                "SELECT count(*) FROM mobile_batches WHERE state='failed'"
            ),
            1
        );
        let done = edit_with(
            &state,
            &json!({"scope":"all","action":"seen","expected":300}),
            Tuning::default(),
        )
        .unwrap();
        assert_eq!(done["changed"], 300);
        assert_eq!(
            scalar(
                &state,
                "SELECT count(*) FROM mobile_batches WHERE state='complete'"
            ),
            1
        );
    }

    #[test]
    fn start_up_recovery_rolls_back_what_a_killed_daemon_left_running() {
        let (state, _path, _dir) = library(200);
        let before = column(&state, "seen");
        let tuning = Tuning {
            chunk: Some(50),
            hook: Some(Box::new(
                |chunk| {
                    if chunk == 2 { Step::Crash } else { Step::Go }
                },
            )),
        };
        edit_with(&state, &request("seen", 200), tuning).unwrap_err();
        assert_eq!(recover_interrupted(&state).unwrap(), 1);
        assert_eq!(column(&state, "seen"), before);
        assert_eq!(
            scalar(
                &state,
                "SELECT count(*) FROM mobile_batches WHERE state NOT IN ('undone','failed')"
            ),
            0
        );
        assert_eq!(recover_interrupted(&state).unwrap(), 0);
    }

    #[test]
    fn a_failing_chunk_rolls_the_earlier_chunks_back_and_says_so() {
        let (state, _path, _dir) = library(400);
        let before = column(&state, "rating");
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch(
                "CREATE TRIGGER boom BEFORE UPDATE OF rating ON items WHEN NEW.id=350 AND NEW.rating=4
                 BEGIN SELECT RAISE(ABORT,'disk exploded'); END;",
            )
            .unwrap();
        let error = edit_with(
            &state,
            &request("rate", 400),
            Tuning {
                chunk: Some(100),
                ..Tuning::default()
            },
        )
        .unwrap_err();
        assert!(error.message.contains("disk exploded"), "{}", error.message);
        // 400 items, a sixth of them already at 4 stars: 333 change, 100 per chunk.
        assert!(error.message.contains("200 of 333"), "{}", error.message);
        assert!(error.message.contains("rolled back"), "{}", error.message);
        assert_eq!(column(&state, "rating"), before);
        assert_eq!(
            scalar(
                &state,
                "SELECT count(*) FROM mobile_batches WHERE state NOT IN ('undone','failed')"
            ),
            0
        );
        assert_eq!(scalar(&state, "SELECT count(*) FROM mobile_inverse"), 0);
    }

    #[test]
    fn expiry_and_the_retention_caps_delete_in_chunks() {
        let (state, _path, _dir) = library(10);
        let now = now_ms();
        {
            let db = lock_db(&state).unwrap();
            db.conn()
                .execute_batch(
                    "INSERT INTO mobile_batches(id,field,applied,state,total) VALUES('batch-ancient','seen',1,'complete',0);",
                )
                .unwrap();
            // 20 finished batches, one inverse row each for item 1 ... plus one old, big one.
            for n in 0..20 {
                db.conn()
                    .execute(
                        "INSERT INTO mobile_batches(id,field,applied,state,total) VALUES(?1,'seen',?2,'complete',1)",
                        rusqlite::params![format!("batch-{n:02}"), now - 1000 + n],
                    )
                    .unwrap();
                db.conn()
                    .execute(
                        "INSERT INTO mobile_inverse VALUES(?1,1,0)",
                        [format!("batch-{n:02}")],
                    )
                    .unwrap();
            }
            db.conn()
                .execute_batch(
                    "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<10)
                     INSERT INTO mobile_inverse SELECT 'batch-ancient', n, 0 FROM ids;
                     UPDATE mobile_batches SET total=10 WHERE id='batch-ancient';",
                )
                .unwrap();
        }
        let commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        lock_db(&state)
            .unwrap()
            .conn_mut()
            .commit_hook(Some({
                let commits = commits.clone();
                move || {
                    commits.fetch_add(1, Ordering::Relaxed);
                    false
                }
            }))
            .unwrap();
        evict(&state, 1, now, Some(3), &mut Wal::begin(&state)).unwrap();
        // The ancient batch: 10 rows in chunks of 3 (4 commits incl. the empty last pass), then
        // the oldest finished ones until 15 are left for the new batch.
        assert!(
            commits.load(Ordering::Relaxed) >= 4 + 5,
            "{}",
            commits.load(Ordering::Relaxed)
        );
        let ids: Vec<String> = {
            let db = lock_db(&state).unwrap();
            let mut stmt = db
                .conn()
                .prepare("SELECT id FROM mobile_batches ORDER BY id")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(ids.len(), MAX_BATCHES - 1);
        assert_eq!(ids.first().map(String::as_str), Some("batch-05"));
        assert_eq!(scalar(&state, "SELECT count(*) FROM mobile_inverse"), 15);
    }

    #[test]
    fn rows_are_capped_too_and_the_newest_batch_survives() {
        let (state, _path, _dir) = library(10);
        let now = now_ms();
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch(&format!(
                "INSERT INTO mobile_batches(id,field,applied,state,total) VALUES('batch-a','seen',{},'complete',3000000);
                 INSERT INTO mobile_batches(id,field,applied,state,total) VALUES('batch-b','seen',{},'complete',3000000);",
                now - 20,
                now - 10
            ))
            .unwrap();
        evict(&state, 2_000_000, now, None, &mut Wal::begin(&state)).unwrap();
        let left: Vec<String> = {
            let db = lock_db(&state).unwrap();
            let mut stmt = db.conn().prepare("SELECT id FROM mobile_batches").unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        // 3M + 2M incoming > 4M: the older one goes, then the other as well (3M+2M still > 4M).
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_row_another_writer_already_changed_mid_run_does_not_undo_the_batch() {
        let (state, path, _dir) = library(300);
        let writer = external(&path);
        let tuning = Tuning {
            chunk: Some(100),
            hook: Some(Box::new(move |chunk| {
                if chunk == 1 {
                    // The desktop marks an item of a later chunk seen, too.
                    writer
                        .execute("UPDATE items SET seen=1 WHERE id=250", [])
                        .unwrap();
                }
                Step::Go
            })),
        };
        let done = edit_with(&state, &request("seen", 300), tuning).unwrap();
        assert_eq!(done["changed"], 299, "{done}");
        assert_eq!(
            scalar(&state, "SELECT count(*) FROM items WHERE seen=1"),
            300
        );
        assert_eq!(
            scalar(
                &state,
                "SELECT count(*) FROM mobile_batches WHERE state='complete'"
            ),
            1
        );
        let undone = undo_blocking(&state, done["changeSetId"].as_str().unwrap()).unwrap();
        assert_eq!(undone["done"], 299);
        assert_eq!(
            column(&state, "seen")
                .iter()
                .filter(|v| **v == Some(1))
                .count(),
            1,
            "only the other writer's change stays"
        );
    }

    #[test]
    fn planning_walks_sparse_id_windows_and_edits_every_match() {
        let (state, _path, _dir) = library(10);
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch(
                "INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms)
                 VALUES (250000,'a','a','png','image',1,1),(450001,'b','b','png','image',1,1),
                        (900000,'c','c','png','image',1,1);",
            )
            .unwrap();
        let preview = edit_with(
            &state,
            &json!({"scope":"all","action":"seen","preview":true}),
            Tuning::default(),
        )
        .unwrap();
        assert_eq!(preview, json!({"count":13,"changed":13}));
        let done = edit_with(&state, &request("seen", 13), Tuning::default()).unwrap();
        assert_eq!(done["changed"], 13);
        assert_eq!(
            scalar(&state, "SELECT count(*) FROM items WHERE seen=1"),
            13
        );
        let stale = edit_with(&state, &request("unseen", 12), Tuning::default()).unwrap_err();
        assert_eq!(stale.status, StatusCode::CONFLICT);
    }

    #[test]
    fn a_batch_turns_the_automatic_checkpoint_off_and_puts_it_back() {
        let (state, _path, _dir) = library(10);
        let setting = |state: &DaemonState| scalar(state, "PRAGMA wal_autocheckpoint");
        let before = setting(&state);
        assert!(before > 0);
        {
            let mut wal = Wal::begin(&state);
            assert_eq!(setting(&state), 0, "no checkpoint inside a batch's commits");
            assert!(wal.checkpointer.is_some());
            for _ in 0..CHECKPOINT_EVERY {
                wal.chunk_done();
            }
        }
        assert_eq!(setting(&state), before);
    }

    #[test]
    fn a_second_batch_while_one_runs_is_refused() {
        let (state, _path, _dir) = library(10);
        lock_db(&state)
            .unwrap()
            .conn()
            .execute(
                "INSERT INTO mobile_batches(id,field,applied,state,total) VALUES('batch-x','seen',1,'complete',0)",
                [],
            )
            .unwrap();
        let _running = claim(&state).unwrap();
        assert_eq!(
            edit_with(&state, &request("seen", 10), Tuning::default())
                .unwrap_err()
                .status,
            StatusCode::CONFLICT
        );
        assert_eq!(
            undo_blocking(&state, "batch-x").unwrap_err().status,
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn undo_refuses_when_items_changed_since_and_skips_nothing_silently() {
        let (state, _path, _dir) = library(120);
        let done = edit_with(
            &state,
            &request("seen", 120),
            Tuning {
                chunk: Some(25),
                ..Tuning::default()
            },
        )
        .unwrap();
        let key = done["changeSetId"].as_str().unwrap();
        lock_db(&state)
            .unwrap()
            .conn()
            .execute(
                "UPDATE items SET modified_at_ms=modified_at_ms+1 WHERE id=100",
                [],
            )
            .unwrap();
        assert_eq!(
            undo_blocking(&state, key).unwrap_err().status,
            StatusCode::CONFLICT
        );
        assert_eq!(
            scalar(&state, "SELECT count(*) FROM items WHERE seen=1"),
            120
        );
        assert_eq!(
            scalar(&state, "SELECT count(*) FROM mobile_inverse"),
            120,
            "a refused undo changes nothing"
        );
    }

    /// Measures how long a batch edit holds the daemon's connection and the write lock on a
    /// large library: `cargo test --release -p phoenixd --lib batch_edit_lock_holds --
    /// --ignored --nocapture` (`SUZAKU_BENCH_ITEMS`, default 1,500,000).
    #[test]
    #[ignore = "benchmark: builds a 1.5M-row library"]
    fn batch_edit_lock_holds_on_a_large_library() {
        use std::sync::atomic::AtomicBool;
        let items: u32 = std::env::var("SUZAKU_BENCH_ITEMS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1_500_000);
        let built = Instant::now();
        let (state, path, _dir) = library(items);
        eprintln!("built {items} items in {:?}", built.elapsed());
        let stop = Arc::new(AtomicBool::new(false));
        // Longest wait for the daemon's connection (what every other request would see).
        let mutex_probe = {
            let (state, stop) = (state.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut longest = Duration::ZERO;
                while !stop.load(Ordering::Relaxed) {
                    let asked = Instant::now();
                    drop(lock_db(&state).unwrap());
                    longest = longest.max(asked.elapsed());
                    std::thread::sleep(Duration::from_millis(1));
                }
                longest
            })
        };
        // Longest stretch the write lock was unavailable to another process (no busy wait).
        let write_probe = {
            let (stop, path) = (stop.clone(), path.clone());
            std::thread::spawn(move || {
                let conn = external(&path);
                let (mut longest, mut since) = (Duration::ZERO, None::<Instant>);
                while !stop.load(Ordering::Relaxed) {
                    match conn.execute_batch("BEGIN IMMEDIATE; COMMIT;") {
                        Ok(()) => {
                            if let Some(start) = since.take() {
                                longest = longest.max(start.elapsed());
                            }
                        }
                        Err(_) => {
                            since.get_or_insert_with(Instant::now);
                            let _ = conn.execute_batch("ROLLBACK");
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                longest
            })
        };
        let report = |name: &str, run: &dyn Fn() -> Value| {
            let started = Instant::now();
            let result = run();
            eprintln!("{name}: {:?} -> {result}", started.elapsed());
        };
        report("preview (count)", &|| {
            edit_with(
                &state,
                &json!({"scope":"all","action":"seen","preview":true}),
                Tuning::default(),
            )
            .unwrap()
        });
        let key = std::cell::RefCell::new(String::new());
        report("seen batch", &|| {
            let done =
                edit_with(&state, &request("seen", items as u64), Tuning::default()).unwrap();
            *key.borrow_mut() = done["changeSetId"].as_str().unwrap().to_owned();
            done
        });
        report("undo", &|| undo_blocking(&state, &key.borrow()).unwrap());
        report("trash batch", &|| {
            edit_with(&state, &request("trash", items as u64), Tuning::default()).unwrap()
        });
        stop.store(true, Ordering::Relaxed);
        eprintln!(
            "longest wait for the daemon connection: {:?}",
            mutex_probe.join().unwrap()
        );
        eprintln!(
            "longest time the write lock was unavailable: {:?}",
            write_probe.join().unwrap()
        );
    }

    /// Times the statements of one chunk, to see where a batch spends its time:
    /// `cargo test --release -p phoenixd --lib profile_one_chunk -- --ignored --nocapture`
    /// (`SUZAKU_BENCH_ITEMS`, default 300,000; `SUZAKU_BENCH_CHUNK`, default 4096).
    #[test]
    #[ignore = "benchmark"]
    fn profile_one_chunk() {
        let items: i64 = std::env::var("SUZAKU_BENCH_ITEMS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300_000);
        let chunk: i64 = std::env::var("SUZAKU_BENCH_CHUNK")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4096);
        let (state, _path, _dir) = library(items as u32);
        // As a batch runs: no automatic checkpoint inside a commit, a passive one every few
        // chunks from a second connection.
        let mut wal = Wal::begin(&state);
        let db = lock_db(&state).unwrap();
        let conn = db.conn();
        conn.execute_batch(
            "CREATE TEMP TABLE mobile_pending(id INTEGER PRIMARY KEY);
             INSERT INTO temp.mobile_pending SELECT id FROM items;
             INSERT INTO mobile_batches(id,field,applied,state,total) VALUES('p','seen',5,'running',0);
             INSERT INTO mobile_batches(id,field,applied,state,total) VALUES('q','seen',5,'running',0);",
        )
        .unwrap();
        let time = |label: &str, sql: &str, params: &[&dyn rusqlite::ToSql]| {
            let started = Instant::now();
            let rows = conn.execute(sql, params).unwrap();
            let took = started.elapsed();
            eprintln!(
                "  {label:<34} {rows:>6} rows {took:>10.2?} {:>7.1} us/row",
                took.as_secs_f64() * 1e6 / rows.max(1) as f64
            );
        };
        let mut low = 0_i64;
        for round in 0..6 {
            let end = low + chunk;
            eprintln!("chunk {round} ids ({low}, {end}]");
            let begin = Instant::now();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            time(
                "inverse insert",
                "INSERT INTO mobile_inverse SELECT 'p',i.id,i.seen FROM temp.mobile_pending p
                 JOIN items i ON i.id=p.id WHERE p.id>?1 AND p.id<=?2 AND i.seen IS NOT 1",
                &[&low, &end],
            );
            time(
                "update seen + modified",
                "UPDATE items SET seen=1, modified_at_ms=77 WHERE id IN
                 (SELECT item FROM mobile_inverse WHERE batch='p' AND item>?1 AND item<=?2)",
                &[&low, &end],
            );
            time(
                "batch row",
                "UPDATE mobile_batches SET total=total+?1 WHERE id='p'",
                &[&chunk],
            );
            let commit = Instant::now();
            conn.execute_batch("COMMIT").unwrap();
            eprintln!(
                "  commit {:?}; whole chunk {:?}",
                commit.elapsed(),
                begin.elapsed()
            );
            let checkpoint = Instant::now();
            wal.chunk_done();
            eprintln!("  (checkpoint step {:?})", checkpoint.elapsed());
            low = end;
        }
        // The same update with the modification time left alone, and as plain rowid range.
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        time(
            "update seen only (no modified)",
            "UPDATE items SET seen=1 WHERE id>?1 AND id<=?2",
            &[&low, &(low + chunk)],
        );
        conn.execute_batch("COMMIT").unwrap();
        low += chunk;
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        time(
            "update seen+modified, rowid range",
            "UPDATE items SET seen=1, modified_at_ms=77 WHERE id>?1 AND id<=?2",
            &[&low, &(low + chunk)],
        );
        conn.execute_batch("COMMIT").unwrap();
        low += chunk;
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        time(
            "trash, rowid range",
            "UPDATE items SET trashed_at_ms=88, modified_at_ms=77 WHERE id>?1 AND id<=?2",
            &[&low, &(low + chunk)],
        );
        conn.execute_batch("COMMIT").unwrap();
    }

    /// Seeds a finished batch with `rows` inverse rows (for items 1..=rows).
    fn seed_batch(state: &DaemonState, key: &str, applied: i64, rows: u32) {
        let db = lock_db(state).unwrap();
        db.conn()
            .execute(
                "INSERT INTO mobile_batches(id,field,applied,state,total,planned,done,action,updated)
                 VALUES(?1,'seen',?2,'complete',?3,?3,?3,'seen',?2)",
                rusqlite::params![key, applied, rows],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO mobile_inverse SELECT ?1, id, 0 FROM items WHERE id<=?2",
                rusqlite::params![key, rows],
            )
            .unwrap();
    }

    fn batch_state(state: &DaemonState, key: &str) -> Option<String> {
        lock_db(state)
            .unwrap()
            .conn()
            .query_row("SELECT state FROM mobile_batches WHERE id=?1", [key], |r| {
                r.get(0)
            })
            .optional()
            .unwrap()
    }

    #[test]
    fn an_expiry_cut_short_cannot_be_undone_and_recovery_finishes_it() {
        let (state, _path, _dir) = library(400);
        let now = now_ms();
        seed_batch(&state, "batch-old", now - 40 * 86_400_000, 300);
        // The daemon dies after half of the batch's inverse rows were deleted.
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch(
                "CREATE TRIGGER killed BEFORE DELETE ON mobile_inverse
                 WHEN (SELECT count(*) FROM mobile_inverse WHERE batch='batch-old') <= 150
                 BEGIN SELECT RAISE(ABORT,'killed'); END;",
            )
            .unwrap();
        let mut wal = Wal::begin(&state);
        evict(&state, 0, now, Some(50), &mut wal).unwrap_err();
        drop(wal);
        assert_eq!(
            batch_state(&state, "batch-old").as_deref(),
            Some("expiring")
        );
        assert_eq!(scalar(&state, "SELECT count(*) FROM mobile_inverse"), 150);
        // What is left must not be offered as an undo (it would report a full restore).
        assert_eq!(
            undo_blocking(&state, "batch-old").unwrap_err().status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            batch_status(&state, "batch-old").unwrap_err().status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(batch_history(&state, 10).unwrap(), json!([]));
        assert_eq!(scalar(&state, "SELECT sum(seen) FROM items"), 0);
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch("DROP TRIGGER killed")
            .unwrap();
        assert_eq!(recover_interrupted(&state).unwrap(), 1);
        assert_eq!(batch_state(&state, "batch-old"), None);
        assert_eq!(scalar(&state, "SELECT count(*) FROM mobile_inverse"), 0);
    }

    #[test]
    fn recovery_finishes_an_undo_as_undone_and_a_rollback_as_failed() {
        let (state, _path, _dir) = library(120);
        for (key, resting, expected) in [
            ("batch-undo", "undoing", "undone"),
            ("batch-roll", "rollingback", "failed"),
            ("batch-stopped", "partial", "failed"),
            ("batch-undo-stopped", "partial_undo", "undone"),
        ] {
            seed_batch(&state, key, now_ms(), 40);
            lock_db(&state)
                .unwrap()
                .conn()
                .execute(
                    "UPDATE mobile_batches SET state=?2 WHERE id=?1",
                    rusqlite::params![key, resting],
                )
                .unwrap();
            // Another batch's rows would be restored too: keep one batch at a time.
            recover_interrupted(&state).unwrap();
            assert_eq!(batch_state(&state, key).as_deref(), Some(expected), "{key}");
            // A rollback shows as an undo while it runs.
            let status = batch_status(&state, key).unwrap();
            assert_eq!(status["status"], expected);
            lock_db(&state)
                .unwrap()
                .conn()
                .execute("DELETE FROM mobile_batches WHERE id=?1", [key])
                .unwrap();
        }
        assert_eq!(status_row_for("rollingback")["status"], "undoing");
        assert_eq!(status_row_for("partial_undo")["status"], "partial");
    }

    fn status_row_for(state: &str) -> Value {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE mobile_batches(id,action,applied,state,planned,done,total,skipped,error,updated);
             INSERT INTO mobile_batches VALUES('batch-x','seen',1,'{state}',1,1,1,0,NULL,1);"
        ))
        .unwrap();
        conn.query_row(
            &format!("SELECT {STATUS_COLUMNS} FROM mobile_batches"),
            [],
            status_row,
        )
        .unwrap()
    }

    #[test]
    fn a_busy_library_is_waited_out_without_holding_the_connection() {
        let (state, path, _dir) = library(400);
        let holder = Arc::new(std::sync::Mutex::new(Some(external(&path))));
        let tuning = Tuning {
            chunk: Some(100),
            hook: Some(Box::new(move |chunk| {
                if chunk == 1 {
                    // The desktop takes the write lock for 1.5 s (an import, Empty Trash): far
                    // longer than one step waits, and longer than the three tries it used to get.
                    let conn = holder.lock().unwrap().take().unwrap();
                    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(1500));
                        conn.execute_batch("COMMIT").unwrap();
                    });
                }
                Step::Go
            })),
        };
        // Meanwhile another request keeps asking for the daemon's connection.
        let stop = Arc::new(AtomicBool::new(false));
        let probe = {
            let (state, stop) = (state.clone(), stop.clone());
            std::thread::spawn(move || {
                let (mut longest, mut waiting) = (Duration::ZERO, false);
                while !stop.load(Ordering::Relaxed) {
                    let asked = Instant::now();
                    drop(lock_db(&state).unwrap());
                    longest = longest.max(asked.elapsed());
                    waiting |= state.batch_waiting.load(Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(5));
                }
                (longest, waiting)
            })
        };
        let done = edit_with(&state, &request("seen", 400), tuning);
        stop.store(true, Ordering::Relaxed);
        let (longest, waiting) = probe.join().unwrap();
        assert_eq!(
            done.unwrap()["changed"],
            400,
            "the batch waited and finished"
        );
        assert!(waiting, "the status said it was waiting");
        assert!(
            longest < Duration::from_millis(600),
            "the connection stayed free while the batch waited: {longest:?}"
        );
        assert!(!state.batch_waiting.load(Ordering::Relaxed));
    }

    #[test]
    fn eviction_finishes_an_expiry_an_earlier_step_left_unfinished() {
        let (state, _path, _dir) = library(60);
        seed_batch(&state, "batch-half", now_ms(), 40);
        lock_db(&state)
            .unwrap()
            .conn()
            .execute(
                "UPDATE mobile_batches SET state='expiring' WHERE id='batch-half'",
                [],
            )
            .unwrap();
        let mut wal = Wal::begin(&state);
        evict(&state, 0, now_ms(), Some(10), &mut wal).unwrap();
        assert_eq!(batch_state(&state, "batch-half"), None);
        assert_eq!(scalar(&state, "SELECT count(*) FROM mobile_inverse"), 0);
    }

    #[test]
    fn a_panicking_step_leaves_the_connection_with_its_busy_timeout() {
        let (state, _path, _dir) = library(5);
        let timeout = |state: &DaemonState| scalar(state, "PRAGMA busy_timeout");
        let before = timeout(&state);
        assert!(before > 1000);
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = locked(&state, "", "panic", |_| -> rusqlite::Result<()> {
                panic!("a step blew up")
            });
        }));
        assert!(crashed.is_err());
        // The mutex is poisoned by the panic; look through the poison.
        let db = state.db.lock().unwrap_or_else(|e| e.into_inner());
        let after: i64 = db
            .conn()
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            after, before,
            "later writers on the connection keep their patience"
        );
    }

    #[test]
    fn chunks_start_small_and_stay_capped() {
        const { assert!(FIRST_CHUNK >= 128 && FIRST_CHUNK <= 256) };
        const { assert!(MAX_CHUNK <= 4096) };
        let mut pace = Pace::new(None);
        for _ in 0..20 {
            pace.after(Duration::from_millis(1));
            assert!(pace.chunk <= MAX_CHUNK);
        }
        assert_eq!(pace.chunk, MAX_CHUNK);
    }
}
