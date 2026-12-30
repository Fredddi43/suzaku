//! Suzaku library HTTP API (`/api/*`): the JSend-enveloped JSON surface used by the desktop
//! helpers and the mobile companion app.
//!
//! Every handler runs its SQLite and filesystem work on a blocking worker. Item and folder ids on
//! the wire are external strings (the Eagle id, or the numeric id as a string when there is no
//! Eagle id); every endpoint also accepts the numeric id as a string.
//!
//! Safety rule: nothing here ever writes to an adopted Eagle `.library`. Uploads and edits only
//! touch Phoenix's SQLite database and `<data_dir>/uploads/`.

use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, MutexGuard};

use axum::{
    Extension, Json,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use phoenix_core::ingest::kind_for;
use phoenix_core::{
    ContentRating, EagleId, FolderId, Item, ItemId, MediaKind, PhoenixError, Provenance,
    TagAssignment, TagId, clamp_rating, normalize_ext,
};
pub use phoenix_core::{now_ms, sanitize_filename};
use phoenix_db::PhoenixDb;
use phoenix_db::folders::FolderRepository;
use phoenix_db::items::{ItemMedia, ItemRepository};
use phoenix_db::tags::TagRepository;
use phoenix_media::ingest::{MediaProbe, decode_oriented, probe_image, probe_video};
use rusqlite::OptionalExtension;
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};

use crate::state::DaemonState;

/// Application name reported by `/api/application/info`.
pub const APP_NAME: &str = "Suzaku";
/// API version reported by `/api/application/info` and `/api/library/info`.
pub const API_VERSION: &str = "4.0.0";
/// Build number reported by `/api/application/info`.
pub const BUILD_VERSION: u64 = 20260401;
/// Default page size of `/api/item/list`.
const LIST_DEFAULT_LIMIT: usize = 200;
/// Hard cap of `/api/item/list`.
const LIST_MAX_LIMIT: usize = 2000;
/// Default / maximum page size of `/api/sync/delta`.
const DELTA_DEFAULT_LIMIT: usize = 1000;
const DELTA_MAX_LIMIT: usize = 5000;
/// `schema_meta` key holding the adopted Eagle library root, if one is configured.
pub const LIBRARY_ROOT_META_KEY: &str = "library_root";
/// Longest accepted upload JSON body (64 MiB).
pub const MAX_UPLOAD_BODY_BYTES: usize = 64 * 1024 * 1024;
/// SQLite parameters per `IN (...)` chunk.
pub(crate) const IN_CHUNK: usize = 500;

/// Wraps a payload in the JSend success envelope.
pub fn success(data: Value) -> Json<Value> {
    Json(json!({ "status": "success", "data": data }))
}

/// JSend error response.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }
    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "status": "error", "error": self.message })),
        )
            .into_response()
    }
}

/// Maps a storage-layer error onto a status code.
pub fn storage(error: PhoenixError) -> ApiError {
    match error {
        PhoenixError::NotFound(message) => ApiError::not_found(message),
        PhoenixError::InvalidInput(message) => ApiError::bad_request(message),
        PhoenixError::Unauthorized(message) => ApiError::forbidden(message),
        PhoenixError::ReadOnly(message) => ApiError::new(StatusCode::LOCKED, message),
        other => ApiError::internal(other.to_string()),
    }
}

pub fn sql_err(context: &'static str) -> impl Fn(rusqlite::Error) -> ApiError {
    move |error| ApiError::internal(format!("{context}: {error}"))
}

pub fn lock_db(state: &DaemonState) -> Result<MutexGuard<'_, PhoenixDb>, ApiError> {
    state
        .db
        .lock()
        .map_err(|_| ApiError::internal("database lock poisoned"))
}

/// [`lock_db`] for a library edit: checks Read-Only Mode again under the writer lock, so a
/// request that waited for the lock while the mode was turned on does not commit.
pub(crate) fn lock_db_writable(state: &DaemonState) -> Result<MutexGuard<'_, PhoenixDb>, ApiError> {
    let db = lock_db(state)?;
    require_writable(state)?;
    Ok(db)
}

pub(crate) fn read_db(state: &DaemonState) -> Result<MutexGuard<'_, PhoenixDb>, ApiError> {
    state.read_db().map_err(storage)
}

/// Keep ids, tags and metadata from the same commit throughout a multi-query page.
pub(crate) fn snapshot(db: &PhoenixDb) -> Result<rusqlite::Transaction<'_>, ApiError> {
    rusqlite::Transaction::new_unchecked(db.conn(), rusqlite::TransactionBehavior::Deferred)
        .map_err(sql_err("start read snapshot"))
}

tokio::task_local! {
    /// Request-scoped caller identity populated by `http::guard_request`.
    pub static REQUEST_CALLER: Caller;
}

std::thread_local! {
    static WORKER_CALLER: std::cell::Cell<Option<Caller>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct CallerGuard(Option<Caller>);

impl CallerGuard {
    pub(crate) fn enter(caller: Caller) -> Self {
        let prev = WORKER_CALLER.with(|slot| slot.replace(Some(caller)));
        Self(prev)
    }
}

impl Drop for CallerGuard {
    fn drop(&mut self) {
        let prev = self.0.take();
        WORKER_CALLER.with(|slot| slot.set(prev));
    }
}

/// Active caller on the current async task or blocking worker; defaults to untrusted/no-session.
pub(crate) fn current_caller() -> Caller {
    if let Some(caller) = WORKER_CALLER.with(std::cell::Cell::get) {
        return caller;
    }
    REQUEST_CALLER.try_with(|c| *c).unwrap_or_default()
}

/// Active non-zero bearer session id for folder-unlock lookups (`None` for MCP and background jobs).
pub(crate) fn current_session_id() -> Option<u64> {
    let sid = current_caller().session_id;
    (sid != 0).then_some(sid)
}

/// Spawns blocking work while forwarding [`current_caller`] into the worker thread.
pub(crate) fn spawn_blocking_with_caller<F, R>(work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let caller = current_caller();
    tokio::task::spawn_blocking(move || {
        let _guard = CallerGuard::enter(caller);
        work()
    })
}

pub(crate) const FORBID_LOCKED_FOLDER: &str = "Folder is password-locked";

/// Appends `EXISTS (SELECT 1 FROM item_folders lf WHERE lf.item_id = <expr> AND ...)`
/// using inline parameters up to 64 folders and `json_each` above 64 folders.
pub(crate) fn append_folder_membership_exists_pub(
    sql: &mut String,
    args: &mut Vec<SqlValue>,
    item_id_expr: &str,
    folder_ids: &[FolderId],
) {
    append_folder_membership_exists(sql, args, item_id_expr, folder_ids);
}

fn append_folder_membership_exists(
    sql: &mut String,
    args: &mut Vec<SqlValue>,
    item_id_expr: &str,
    folder_ids: &[FolderId],
) {
    debug_assert!(!folder_ids.is_empty());
    if folder_ids.len() <= 64 {
        let marks = placeholders(args.len(), folder_ids.len());
        args.extend(
            folder_ids
                .iter()
                .map(|fid| SqlValue::Integer(i64::from(fid.0))),
        );
        sql.push_str(&format!(
            "EXISTS (SELECT 1 FROM item_folders lf \
             WHERE lf.item_id = {item_id_expr} AND lf.folder_id IN ({marks}))"
        ));
    } else {
        let mut json_arr = String::with_capacity(folder_ids.len() * 6 + 2);
        json_arr.push('[');
        for (idx, fid) in folder_ids.iter().enumerate() {
            if idx > 0 {
                json_arr.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(json_arr, "{}", fid.0);
        }
        json_arr.push(']');
        let idx = args.len() + 1;
        args.push(SqlValue::Text(json_arr));
        sql.push_str(&format!(
            "EXISTS (SELECT 1 FROM item_folders lf \
             WHERE lf.item_id = {item_id_expr} \
               AND lf.folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?{idx})))"
        ));
    }
}

/// Appends ` AND NOT EXISTS (SELECT 1 FROM item_folders lf WHERE lf.item_id = <expr> AND ...)`
/// using inline parameters up to 64 folders and `json_each` above 64 folders.
pub(crate) fn append_excluded_folders_clause(
    sql: &mut String,
    args: &mut Vec<SqlValue>,
    item_id_expr: &str,
    locked_ids: &[FolderId],
) {
    if locked_ids.is_empty() {
        return;
    }
    sql.push_str(" AND NOT ");
    append_folder_membership_exists(sql, args, item_id_expr, locked_ids);
}

/// Appends ` AND <folder_id_expr> NOT IN (...)` (inline up to 64 folders, `json_each` above 64).
pub(crate) fn append_excluded_folder_id_clause(
    sql: &mut String,
    args: &mut Vec<SqlValue>,
    folder_id_expr: &str,
    locked_ids: &[FolderId],
) {
    if locked_ids.is_empty() {
        return;
    }
    if locked_ids.len() <= 64 {
        let marks = placeholders(args.len(), locked_ids.len());
        args.extend(
            locked_ids
                .iter()
                .map(|fid| SqlValue::Integer(i64::from(fid.0))),
        );
        sql.push_str(&format!(" AND {folder_id_expr} NOT IN ({marks})"));
    } else {
        let mut json_arr = String::with_capacity(locked_ids.len() * 6 + 2);
        json_arr.push('[');
        for (idx, fid) in locked_ids.iter().enumerate() {
            if idx > 0 {
                json_arr.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(json_arr, "{}", fid.0);
        }
        json_arr.push(']');
        let idx = args.len() + 1;
        args.push(SqlValue::Text(json_arr));
        sql.push_str(&format!(
            " AND {folder_id_expr} NOT IN (SELECT CAST(value AS INTEGER) FROM json_each(?{idx}))"
        ));
    }
}

/// Counts active (non-trashed) items excluding any item filed in `locked_ids`.
pub(crate) fn count_visible_items(
    db: &PhoenixDb,
    locked_ids: &[FolderId],
) -> Result<u64, ApiError> {
    if locked_ids.is_empty() {
        return db.count_items(false).map_err(storage);
    }
    let mut sql = String::from("SELECT COUNT(*) FROM items i WHERE i.trashed_at_ms IS NULL");
    let mut args = Vec::new();
    append_excluded_folders_clause(&mut sql, &mut args, "i.id", locked_ids);
    let count: i64 = db
        .conn()
        .query_row(&sql, rusqlite::params_from_iter(args), |r| r.get(0))
        .map_err(sql_err("count visible items"))?;
    Ok(u64::try_from(count).unwrap_or(0))
}

/// Returns every tag ID whose descendant subtree (itself + all recursive children via
/// `tags.parent_id`) has at least one item assignment total and ZERO item assignments on unlocked
/// items. Both leaf vault-only tags and 0-direct-item parent container tags whose only children
/// are vault-only are hidden. Cycle-safe.
pub(crate) fn hidden_tag_ids_in_conn(
    conn: &rusqlite::Connection,
    locked_ids: &[FolderId],
) -> Result<HashSet<TagId>, ApiError> {
    if locked_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let mut parent_of: HashMap<TagId, Option<TagId>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare_cached("SELECT id, parent_id FROM tags")
            .map_err(sql_err("prepare tag parents"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    TagId(r.get::<_, u32>(0)?),
                    r.get::<_, Option<u32>>(1)?.map(TagId),
                ))
            })
            .map_err(sql_err("query tag parents"))?;
        for row in rows {
            let (id, pid) = row.map_err(sql_err("read tag parent"))?;
            parent_of.insert(id, pid);
        }
    }
    if parent_of.is_empty() {
        return Ok(HashSet::new());
    }

    let mut direct_any: Vec<TagId> = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached("SELECT DISTINCT tag_id FROM item_tags")
            .map_err(sql_err("prepare assigned tags"))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, u32>(0).map(TagId))
            .map_err(sql_err("query assigned tags"))?;
        for row in rows {
            direct_any.push(row.map_err(sql_err("read assigned tag"))?);
        }
    }
    if direct_any.is_empty() {
        return Ok(HashSet::new());
    }

    let mut direct_unlocked: Vec<TagId> = Vec::new();
    {
        let mut sql = String::from("SELECT DISTINCT it.tag_id FROM item_tags it WHERE 1 = 1");
        let mut args = Vec::new();
        append_excluded_folders_clause(&mut sql, &mut args, "it.item_id", locked_ids);
        let mut stmt = conn
            .prepare(&sql)
            .map_err(sql_err("prepare unlocked assigned tags"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                r.get::<_, u32>(0).map(TagId)
            })
            .map_err(sql_err("query unlocked assigned tags"))?;
        for row in rows {
            direct_unlocked.push(row.map_err(sql_err("read unlocked assigned tag"))?);
        }
    }

    let propagate = |seeds: &[TagId]| -> HashSet<TagId> {
        let mut out = HashSet::with_capacity(seeds.len());
        for &seed in seeds {
            let mut cur = Some(seed);
            while let Some(tid) = cur {
                if !out.insert(tid) {
                    break;
                }
                cur = parent_of.get(&tid).copied().flatten();
            }
        }
        out
    };
    let subtree_any = propagate(&direct_any);
    let subtree_unlocked = propagate(&direct_unlocked);

    Ok(subtree_any
        .into_iter()
        .filter(|tid| !subtree_unlocked.contains(tid))
        .collect())
}

/// Returns every tag that is NOT hidden for `locked_ids` (unused tags and tags whose descendant
/// subtree contains at least one unlocked item stay visible). Clears `parent_id` if a visible
/// tag's parent is itself hidden so hidden tag IDs never leak.
pub(crate) fn visible_tags(
    db: &PhoenixDb,
    locked_ids: &[FolderId],
) -> Result<Vec<phoenix_core::Tag>, ApiError> {
    let mut tags = db.list_tags().map_err(storage)?;
    if locked_ids.is_empty() || tags.is_empty() {
        return Ok(tags);
    }
    let hidden = hidden_tag_ids_in_conn(db.conn(), locked_ids)?;
    if hidden.is_empty() {
        return Ok(tags);
    }
    tags.retain(|t| !hidden.contains(&t.id));
    for tag in &mut tags {
        if let Some(pid) = tag.parent_id
            && hidden.contains(&pid)
        {
            tag.parent_id = None;
        }
    }
    Ok(tags)
}

/// Counts tags visible when `locked_ids` are locked (excludes vault-only tags and vault-only
/// parent container tags).
pub(crate) fn count_visible_tags(db: &PhoenixDb, locked_ids: &[FolderId]) -> Result<i64, ApiError> {
    let total: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
        .map_err(sql_err("count tags"))?;
    if locked_ids.is_empty() || total == 0 {
        return Ok(total);
    }
    let hidden = hidden_tag_ids_in_conn(db.conn(), locked_ids)?;
    Ok((total - i64::try_from(hidden.len()).unwrap_or(0)).max(0))
}

/// Returns `true` when any item currently carrying `tag_id` belongs to a folder in `locked_ids`.
pub(crate) fn tag_touches_locked_items_in_conn(
    conn: &rusqlite::Connection,
    tag_id: u32,
    locked_ids: &[FolderId],
) -> Result<bool, ApiError> {
    if locked_ids.is_empty() {
        return Ok(false);
    }
    let mut sql =
        String::from("SELECT EXISTS (SELECT 1 FROM item_tags it WHERE it.tag_id = ?1 AND ");
    let mut args = vec![SqlValue::Integer(i64::from(tag_id))];
    append_folder_membership_exists(&mut sql, &mut args, "it.item_id", locked_ids);
    sql.push(')');
    conn.query_row(&sql, rusqlite::params_from_iter(args), |r| r.get(0))
        .map_err(sql_err("check locked tag items"))
}

/// Recomputes direct counts and covers for any unlocked folder that shares an item with a locked
/// folder (or whose explicit `cover_item_id` belongs to a locked folder), so multi-homed vault
/// items never leak into public folder counts or covers.
pub(crate) fn adjust_folders_for_locked_items(
    db: &PhoenixDb,
    folders: &mut [phoenix_core::Folder],
    mut covers: Option<&mut HashMap<u32, String>>,
    locked_ids: &[FolderId],
) -> Result<(), ApiError> {
    if locked_ids.is_empty() || folders.is_empty() {
        return Ok(());
    }
    let locked_set: HashSet<FolderId> = locked_ids.iter().copied().collect();

    // 1. Find unlocked folders containing at least one item also filed in a locked folder.
    let mut affected: HashSet<u32> = HashSet::new();
    {
        let mut sql = String::from("SELECT DISTINCT ifr.folder_id FROM item_folders ifr WHERE ");
        let mut args = Vec::new();
        append_folder_membership_exists(&mut sql, &mut args, "ifr.item_id", locked_ids);
        append_excluded_folder_id_clause(&mut sql, &mut args, "ifr.folder_id", locked_ids);
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare affected folders"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| r.get::<_, u32>(0))
            .map_err(sql_err("query affected folders"))?;
        for row in rows {
            affected.insert(row.map_err(sql_err("read affected folder"))?);
        }
    }

    // 2. Also check any unlocked folder whose explicit stored `cover_item_id` is in a locked folder
    //    (even if that item was unfiled from the public folder after being set as cover).
    let explicit_covers: Vec<(u32, ItemId)> = folders
        .iter()
        .filter(|f| !locked_set.contains(&f.id))
        .filter_map(|f| f.cover_item_id.map(|cid| (f.id.0, cid)))
        .collect();
    let mut locked_explicit_covers: HashSet<ItemId> = HashSet::new();
    if !explicit_covers.is_empty() {
        let cover_ids: Vec<ItemId> = explicit_covers.iter().map(|(_, cid)| *cid).collect();
        let locked_cover_set =
            phoenix_db::folders::locked_item_ids_among_in_conn(db.conn(), &cover_ids, locked_ids)
                .map_err(storage)?;
        for (fid, cid) in explicit_covers {
            if locked_cover_set.contains(&cid) {
                locked_explicit_covers.insert(cid);
                affected.insert(fid);
            }
        }
    }

    if affected.is_empty() {
        return Ok(());
    }

    // 3. Recompute direct counts and unlocked cover for each affected unlocked folder.
    for folder in folders.iter_mut() {
        if locked_set.contains(&folder.id) || !affected.contains(&folder.id.0) {
            continue;
        }
        let mut count_sql = String::from(
            "SELECT
                COUNT(ifr.item_id) FILTER (WHERE i.trashed_at_ms IS NULL),
                COUNT(ifr.item_id) FILTER (WHERE i.trashed_at_ms IS NULL AND i.seen = 0)
             FROM item_folders ifr
             JOIN items i ON i.id = ifr.item_id
             WHERE ifr.folder_id = ?1",
        );
        let mut count_args = vec![SqlValue::Integer(i64::from(folder.id.0))];
        append_excluded_folders_clause(&mut count_sql, &mut count_args, "ifr.item_id", locked_ids);
        let (item_count, unseen_count): (i64, i64) = db
            .conn()
            .query_row(&count_sql, rusqlite::params_from_iter(count_args), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(sql_err("recompute unlocked folder counts"))?;
        folder.item_count = u32::try_from(item_count).unwrap_or(0);
        folder.unseen_count = u32::try_from(unseen_count).unwrap_or(0);

        // Keep explicit cover if it is active and not locked; otherwise pick first active unlocked item.
        let mut resolved_cover: Option<(ItemId, String)> = None;
        if let Some(cid) = folder.cover_item_id
            && !locked_explicit_covers.contains(&cid)
        {
            let mut explicit_sql = String::from(
                "SELECT i.id, i.eagle_id FROM items i
                 WHERE i.id = ?1 AND i.trashed_at_ms IS NULL",
            );
            let mut explicit_args = vec![SqlValue::Integer(i64::from(cid.0))];
            append_excluded_folders_clause(
                &mut explicit_sql,
                &mut explicit_args,
                "i.id",
                locked_ids,
            );
            resolved_cover = db
                .conn()
                .query_row(
                    &explicit_sql,
                    rusqlite::params_from_iter(explicit_args),
                    |r| Ok((ItemId(r.get::<_, u32>(0)?), r.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(sql_err("check explicit folder cover"))?;
        }
        if resolved_cover.is_none() {
            let mut cover_sql = String::from(
                "SELECT i.id, i.eagle_id
                 FROM item_folders ifr
                 JOIN items i ON i.id = ifr.item_id
                 WHERE ifr.folder_id = ?1 AND i.trashed_at_ms IS NULL",
            );
            let mut cover_args = vec![SqlValue::Integer(i64::from(folder.id.0))];
            append_excluded_folders_clause(
                &mut cover_sql,
                &mut cover_args,
                "ifr.item_id",
                locked_ids,
            );
            cover_sql.push_str(" ORDER BY ifr.position ASC, ifr.item_id ASC LIMIT 1");
            resolved_cover = db
                .conn()
                .query_row(&cover_sql, rusqlite::params_from_iter(cover_args), |r| {
                    Ok((ItemId(r.get::<_, u32>(0)?), r.get::<_, String>(1)?))
                })
                .optional()
                .map_err(sql_err("pick unlocked folder cover"))?;
        }
        match resolved_cover {
            Some((cid, eagle_id)) => {
                folder.cover_item_id = Some(cid);
                if let Some(map) = covers.as_deref_mut() {
                    map.insert(folder.id.0, eagle_id);
                }
            }
            None => {
                folder.cover_item_id = None;
                if let Some(map) = covers.as_deref_mut() {
                    map.remove(&folder.id.0);
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn ensure_folder_unlocked(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    folder_id: FolderId,
) -> Result<(), ApiError> {
    let locked = state
        .locked_folder_set_for(db, session_id)
        .map_err(storage)?;
    if locked.contains(&folder_id) {
        return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
    }
    Ok(())
}

pub(crate) fn ensure_item_unlocked(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    item_id: ItemId,
) -> Result<(), ApiError> {
    let locked_ids = state
        .locked_folder_ids_for(db, session_id)
        .map_err(storage)?;
    if locked_ids.is_empty() {
        return Ok(());
    }
    let is_locked: bool = if locked_ids.len() <= 64 {
        let marks = placeholders(1, locked_ids.len());
        let mut args = Vec::with_capacity(1 + locked_ids.len());
        args.push(SqlValue::Integer(i64::from(item_id.0)));
        args.extend(
            locked_ids
                .iter()
                .map(|fid| SqlValue::Integer(i64::from(fid.0))),
        );
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM item_folders WHERE item_id = ?1 AND folder_id IN ({marks}))"
        );
        db.conn()
            .query_row(&sql, rusqlite::params_from_iter(args), |row| row.get(0))
            .map_err(sql_err("check item folder lock"))?
    } else {
        let mut json_arr = String::with_capacity(locked_ids.len() * 6 + 2);
        json_arr.push('[');
        for (idx, fid) in locked_ids.iter().enumerate() {
            if idx > 0 {
                json_arr.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(json_arr, "{}", fid.0);
        }
        json_arr.push(']');
        db.conn()
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM item_folders
                     WHERE item_id = ?1
                       AND folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))
                 )",
                rusqlite::params![i64::from(item_id.0), json_arr],
                |row| row.get(0),
            )
            .map_err(sql_err("check item folder lock"))?
    };
    if is_locked {
        return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
    }
    Ok(())
}

/// Like [`ensure_item_unlocked`], but maps a locked-folder `403` to uniform `404 item <raw> not
/// found` so read endpoints (`/api/item/info`, `/api/item/comments`, MCP `suzaku_get_item`) do
/// not act as a 403-vs-404 existence oracle.
pub(crate) fn ensure_item_visible_or_not_found(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    item_id: ItemId,
    raw: &str,
) -> Result<(), ApiError> {
    match ensure_item_unlocked(state, db, session_id, item_id) {
        Ok(()) => Ok(()),
        Err(err) if err.status == StatusCode::FORBIDDEN => {
            Err(ApiError::not_found(format!("item {raw} not found")))
        }
        Err(err) => Err(err),
    }
}

/// Batched form of [`ensure_item_unlocked`]: verifies all `item_ids` against the caller's locked
/// folder set in a single `json_each` SQLite query.
pub(crate) fn ensure_items_unlocked(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    item_ids: &[ItemId],
) -> Result<(), ApiError> {
    if !state
        .locked_item_ids_among(db, session_id, item_ids)
        .map_err(storage)?
        .is_empty()
    {
        return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
    }
    Ok(())
}

/// Runs `work` on the blocking pool and turns the result into a JSend response.
pub async fn run_json<F>(work: F) -> Response
where
    F: FnOnce() -> Result<Value, ApiError> + Send + 'static,
{
    match spawn_blocking_with_caller(work).await {
        Ok(Ok(data)) => success(data).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => ApiError::internal(format!("api worker failed: {error}")).into_response(),
    }
}

/// Result of a conditional JSON endpoint: either `304 Not Modified` (no body, skipping SQLite
/// directory queries), a standard `200 OK` JSend payload, or a pre-serialized (and optionally
/// pre-compressed gzip) cached directory payload stamped with its boot-scoped weak `ETag`.
pub(crate) enum ConditionalJson {
    NotModified {
        etag: String,
    },
    Ok {
        etag: String,
        data: Value,
    },
    Cached {
        payload: crate::state::CachedDirectoryPayload,
        accept_gzip: bool,
    },
}

impl IntoResponse for ConditionalJson {
    fn into_response(self) -> Response {
        let (mut response, etag) = match self {
            ConditionalJson::NotModified { etag } => {
                (StatusCode::NOT_MODIFIED.into_response(), etag)
            }
            ConditionalJson::Ok { etag, data } => (success(data).into_response(), etag),
            ConditionalJson::Cached {
                payload,
                accept_gzip,
            } => {
                let mut resp = if accept_gzip && let Some(gz) = payload.gzip {
                    let mut r = (StatusCode::OK, gz).into_response();
                    r.headers_mut()
                        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                    r
                } else {
                    (StatusCode::OK, payload.json).into_response()
                };
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                (resp, payload.etag)
            }
        };
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&etag) {
            headers.insert(header::ETAG, value);
        }
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-cache"),
        );
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        response
    }
}

/// Returns true when `Accept-Encoding` explicitly allows `gzip` with a positive q-value.
/// Clients asking only for `br`, `identity`, or `gzip;q=0` / `gzip;q=NaN` get `false` so
/// `http::json_compression_layer` serves their requested encoding.
pub(crate) fn accepts_gzip(headers: &HeaderMap) -> bool {
    for raw in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        for item in text.split(',') {
            let mut parts = item.split(';');
            let encoding = parts.next().unwrap_or_default().trim();
            if !encoding.eq_ignore_ascii_case("gzip") {
                continue;
            }
            let mut q_ok = true;
            for param in parts {
                let Some((k, v)) = param.trim().split_once('=') else {
                    continue;
                };
                if k.trim().eq_ignore_ascii_case("q") {
                    match v.trim().parse::<f32>() {
                        Ok(q) if q > 0.0 => {}
                        _ => q_ok = false,
                    }
                }
            }
            if q_ok {
                return true;
            }
        }
    }
    false
}

fn encode_cached_directory_payload(
    etag: String,
    data: Value,
) -> Result<crate::state::CachedDirectoryPayload, ApiError> {
    let envelope = json!({ "status": "success", "data": data });
    let bytes = serde_json::to_vec(&envelope)
        .map_err(|e| ApiError::internal(format!("serialize directory json: {e}")))?;
    let gzip = if bytes.len() >= crate::state::DIRECTORY_GZIP_MIN_BYTES {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write as _;
        let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 4), Compression::new(4));
        if encoder.write_all(&bytes).is_ok()
            && let Ok(compressed) = encoder.finish()
            && compressed.len() < bytes.len()
        {
            Some(axum::body::Bytes::from(compressed))
        } else {
            None
        }
    } else {
        None
    };
    Ok(crate::state::CachedDirectoryPayload {
        etag,
        json: axum::body::Bytes::from(bytes),
        gzip,
    })
}

pub(crate) async fn run_conditional_json<F>(work: F) -> Response
where
    F: FnOnce() -> Result<ConditionalJson, ApiError> + Send + 'static,
{
    match spawn_blocking_with_caller(work).await {
        Ok(Ok(reply)) => reply.into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => ApiError::internal(format!("api worker failed: {error}")).into_response(),
    }
}

pub(crate) fn etag_list_matches(if_none_match: &[HeaderValue], etag: &str) -> bool {
    if_none_match
        .iter()
        .any(|value| crate::original::etag_matches(value, etag))
}

/// Reads `schema_meta['library_root']`, which is only present after an adopt.
pub fn read_library_root(db: &PhoenixDb) -> Result<Option<String>, ApiError> {
    db.conn()
        .query_row(
            "SELECT value FROM schema_meta WHERE key = ?1",
            [LIBRARY_ROOT_META_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_err("read library_root"))
}

/// Resolves an external (Eagle) id or a dense numeric id to the numeric id.
pub fn resolve_item_id(db: &PhoenixDb, raw: &str) -> Result<Option<u32>, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let by_eagle: Option<i64> = db
        .conn()
        .query_row("SELECT id FROM items WHERE eagle_id = ?1", [raw], |row| {
            row.get(0)
        })
        .optional()
        .map_err(sql_err("look up eagle id"))?;
    if let Some(id) = by_eagle {
        return Ok(u32::try_from(id).ok());
    }
    if let Ok(numeric) = raw.parse::<u32>() {
        let found: Option<i64> = db
            .conn()
            .query_row(
                "SELECT id FROM items WHERE id = ?1",
                [i64::from(numeric)],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err("look up item id"))?;
        return Ok(found.map(|_| numeric));
    }
    Ok(None)
}

/// Batch form of [`resolve_item_id`]: resolves every raw id in at most two cached `json_each`
/// queries and returns the found numeric ids in input order, without duplicates. As there, an
/// external (Eagle) id wins over a numeric id with the same spelling.
pub fn resolve_item_ids(db: &PhoenixDb, raws: &[String]) -> Result<Vec<u32>, ApiError> {
    Ok(resolve_item_ids_with_missing(db, raws)?.0)
}

/// Batch form of [`resolve_item_id`] returning one `Option<u32>` per element of `raws`,
/// in input order (preserving duplicates), using at most two cached `json_each` queries.
/// As in [`resolve_item_id`], an external (Eagle) id wins over a numeric id with the same spelling.
pub fn resolve_item_id_vec(db: &PhoenixDb, raws: &[String]) -> Result<Vec<Option<u32>>, ApiError> {
    let trimmed: Vec<&str> = raws
        .iter()
        .map(|raw| raw.trim())
        .filter(|raw| !raw.is_empty())
        .collect();
    let mut by_eagle: HashMap<String, i64> = HashMap::new();
    if !trimmed.is_empty() {
        let eagle_json = serde_json::to_string(&trimmed)
            .map_err(|e| ApiError::internal(format!("encode eagle lookup ids: {e}")))?;
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT eagle_id, id FROM items WHERE eagle_id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(sql_err("prepare eagle id lookup"))?;
        let rows = stmt
            .query_map([eagle_json], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(sql_err("look up eagle ids"))?;
        for row in rows {
            let (eagle_id, id) = row.map_err(sql_err("read eagle id row"))?;
            by_eagle.insert(eagle_id, id);
        }
    }
    let numeric: Vec<u32> = trimmed
        .iter()
        .filter(|raw| !by_eagle.contains_key(**raw))
        .filter_map(|raw| raw.parse::<u32>().ok())
        .collect();
    let mut existing: HashSet<u32> = HashSet::new();
    if !numeric.is_empty() {
        let numeric_json = serde_json::to_string(&numeric)
            .map_err(|e| ApiError::internal(format!("encode numeric lookup ids: {e}")))?;
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT id FROM items WHERE id IN (SELECT value FROM json_each(?1))")
            .map_err(sql_err("prepare item id lookup"))?;
        let rows = stmt
            .query_map([numeric_json], |row| row.get::<_, i64>(0))
            .map_err(sql_err("look up item ids"))?;
        for row in rows {
            if let Ok(id) = u32::try_from(row.map_err(sql_err("read item id row"))?) {
                existing.insert(id);
            }
        }
    }
    Ok(raws
        .iter()
        .map(|raw| {
            let t = raw.trim();
            if t.is_empty() {
                None
            } else {
                match by_eagle.get(t) {
                    Some(id) => u32::try_from(*id).ok(),
                    None => t.parse::<u32>().ok().filter(|id| existing.contains(id)),
                }
            }
        })
        .collect())
}

/// Like [`resolve_item_ids`], also returning any raw input strings (in request order) that did not
/// resolve to an existing item so callers can reject unknown ids with `404` without N+1 re-queries.
pub fn resolve_item_ids_with_missing(
    db: &PhoenixDb,
    raws: &[String],
) -> Result<(Vec<u32>, Vec<String>), ApiError> {
    let resolved = resolve_item_id_vec(db, raws)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut missing = Vec::new();
    for (raw, id) in raws.iter().zip(resolved) {
        match id {
            Some(id) => {
                if seen.insert(id) {
                    out.push(id);
                }
            }
            None => missing.push(raw.clone()),
        }
    }
    Ok((out, missing))
}

/// External (Eagle) id of each given item that exists, in one slim query per chunk.
pub fn external_id_map(db: &PhoenixDb, ids: &[u32]) -> Result<HashMap<u32, String>, ApiError> {
    let mut map = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(IN_CHUNK) {
        let sql = format!(
            "SELECT id, eagle_id FROM items WHERE id IN ({})",
            placeholders(0, chunk.len())
        );
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare external ids"))?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(chunk.iter().map(|id| i64::from(*id))),
                |row| Ok((row.get::<_, i64>(0)? as u32, row.get::<_, String>(1)?)),
            )
            .map_err(sql_err("query external ids"))?;
        for row in rows {
            let (id, eagle_id) = row.map_err(sql_err("read external id row"))?;
            map.insert(id, eagle_id);
        }
    }
    Ok(map)
}

/// Resolves an id to the stored item.
pub fn resolve_item(db: &PhoenixDb, raw: &str) -> Result<Option<Item>, ApiError> {
    match resolve_item_id(db, raw)? {
        Some(id) => db.get_item(ItemId(id)).map_err(storage),
        None => Ok(None),
    }
}

/// Resolves a folder id (external or numeric string) to the numeric folder id.
pub fn resolve_folder_id(db: &PhoenixDb, raw: &str) -> Result<Option<u32>, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let by_eagle: Option<i64> = db
        .conn()
        .query_row("SELECT id FROM folders WHERE eagle_id = ?1", [raw], |row| {
            row.get(0)
        })
        .optional()
        .map_err(sql_err("look up folder eagle id"))?;
    if let Some(id) = by_eagle {
        return Ok(u32::try_from(id).ok());
    }
    if let Ok(numeric) = raw.parse::<u32>() {
        let found: Option<i64> = db
            .conn()
            .query_row(
                "SELECT id FROM folders WHERE id = ?1",
                [i64::from(numeric)],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_err("look up folder id"))?;
        return Ok(found.map(|_| numeric));
    }
    Ok(None)
}

fn split_csv(value: Option<&String>) -> Vec<String> {
    value
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_bool(params: &HashMap<String, String>, key: &str) -> Option<bool> {
    params
        .get(key)
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        })
}

pub(crate) fn placeholders(first: usize, count: usize) -> String {
    (0..count)
        .map(|offset| format!("?{}", first + offset + 1))
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------------------------
// Item records and JSON
// ---------------------------------------------------------------------------------------------

/// One item row with its relations, ready to serialize.
pub struct ItemRecord {
    pub image_edit: Option<phoenix_core::ItemEdit>,
    pub digest: Option<String>,
    pub numeric_id: u32,
    pub eagle_id: String,
    pub name: String,
    pub ext: String,
    pub kind: String,
    pub size: i64,
    pub width: i64,
    pub height: i64,
    pub duration_ms: Option<i64>,
    pub created: i64,
    pub modified: i64,
    pub rating: i64,
    pub favourite: bool,
    pub seen: bool,
    pub trashed: Option<i64>,
    pub url: Option<String>,
    pub annotation: Option<String>,
    pub comment_count: u32,
    pub tags: Vec<String>,
    pub folders: Vec<String>,
    pub folder_positions: serde_json::Map<String, Value>,
    pub palettes: Vec<String>,
}

/// Loads the given items (and their confirmed tags, folders and palettes) in a handful of
/// queries. The result keeps the order of `ids`; missing ids are skipped.
pub fn load_records(db: &PhoenixDb, ids: &[u32]) -> Result<Vec<ItemRecord>, ApiError> {
    let mut by_id: HashMap<u32, ItemRecord> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(IN_CHUNK) {
        let marks = placeholders(0, chunk.len());
        let args = || rusqlite::params_from_iter(chunk.iter().map(|id| i64::from(*id)));

        let sql = format!(
            "SELECT id, eagle_id, name, ext, kind, size_bytes, width, height, duration_ms,
                    created_at_ms, modified_at_ms, rating, favourite, seen, trashed_at_ms,
                    url, annotation, NULLIF(hex(blake3_hash),''),
                    EXISTS(SELECT 1 FROM item_edits e WHERE e.item_id=items.id)
             FROM items WHERE id IN ({marks})"
        );
        let mut stmt = db.conn().prepare(&sql).map_err(sql_err("prepare items"))?;
        let rows = stmt
            .query_map(args(), |row| {
                Ok(ItemRecord {
                    numeric_id: row.get::<_, i64>(0)? as u32,
                    eagle_id: row.get(1)?,
                    name: row.get(2)?,
                    ext: row.get(3)?,
                    kind: row.get(4)?,
                    size: row.get(5)?,
                    width: row.get(6)?,
                    height: row.get(7)?,
                    duration_ms: row.get(8)?,
                    created: row.get(9)?,
                    modified: row.get(10)?,
                    rating: row.get(11)?,
                    favourite: row.get::<_, i64>(12)? != 0,
                    seen: row.get::<_, i64>(13)? != 0,
                    trashed: row.get(14)?,
                    url: row.get(15)?,
                    annotation: row.get(16)?,
                    digest: row.get(17)?,
                    image_edit: row
                        .get::<_, bool>(18)?
                        .then(phoenix_core::ItemEdit::default),
                    comment_count: 0,
                    tags: Vec::new(),
                    folders: Vec::new(),
                    folder_positions: serde_json::Map::new(),
                    palettes: Vec::new(),
                })
            })
            .map_err(sql_err("query items"))?;
        let mut edited = Vec::new();
        for row in rows {
            let record = row.map_err(sql_err("read item row"))?;
            if record.image_edit.is_some() {
                edited.push(ItemId(record.numeric_id));
            }
            by_id.insert(record.numeric_id, record);
        }
        // One lookup for the whole chunk's edits, only when some item has one.
        if !edited.is_empty() {
            let edits = phoenix_db::edits::get_item_edits(db.conn(), &edited).map_err(storage)?;
            for id in &edited {
                if let Some(record) = by_id.get_mut(&id.0) {
                    record.image_edit = edits.get(id).cloned();
                }
            }
        }

        let sql = format!(
            "SELECT it.item_id, t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id
             WHERE it.suggested = 0 AND it.item_id IN ({marks}) ORDER BY it.item_id, t.name"
        );
        let mut stmt = db.conn().prepare(&sql).map_err(sql_err("prepare tags"))?;
        let rows = stmt
            .query_map(args(), |row| {
                Ok((row.get::<_, i64>(0)? as u32, row.get::<_, String>(1)?))
            })
            .map_err(sql_err("query tags"))?;
        for row in rows {
            let (id, name) = row.map_err(sql_err("read tag row"))?;
            if let Some(record) = by_id.get_mut(&id) {
                record.tags.push(name);
            }
        }

        let sql = format!(
            "SELECT ifr.item_id, COALESCE(f.eagle_id, CAST(f.id AS TEXT)), ifr.position
             FROM item_folders ifr JOIN folders f ON f.id = ifr.folder_id
             WHERE ifr.item_id IN ({marks}) ORDER BY ifr.item_id, ifr.position, f.id"
        );
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare item folders"))?;
        let rows = stmt
            .query_map(args(), |row| {
                Ok((
                    row.get::<_, i64>(0)? as u32,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(sql_err("query item folders"))?;
        for row in rows {
            let (id, folder, pos) = row.map_err(sql_err("read item folder row"))?;
            if let Some(record) = by_id.get_mut(&id) {
                record
                    .folder_positions
                    .insert(folder.clone(), Value::from(pos));
                record.folders.push(folder);
            }
        }

        let sql = format!(
            "SELECT item_id, r, g, b FROM item_palettes WHERE item_id IN ({marks})
             ORDER BY item_id, rank"
        );
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare palettes"))?;
        let rows = stmt
            .query_map(args(), |row| {
                Ok((
                    row.get::<_, i64>(0)? as u32,
                    row.get::<_, i64>(1)? as u8,
                    row.get::<_, i64>(2)? as u8,
                    row.get::<_, i64>(3)? as u8,
                ))
            })
            .map_err(sql_err("query palettes"))?;
        for row in rows {
            let (id, r, g, b) = row.map_err(sql_err("read palette row"))?;
            if let Some(record) = by_id.get_mut(&id) {
                record.palettes.push(format!("#{r:02x}{g:02x}{b:02x}"));
            }
        }

        let sql = format!(
            "SELECT item_id, COUNT(*) FROM item_comments WHERE item_id IN ({marks}) GROUP BY item_id"
        );
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare comment counts"))?;
        let rows = stmt
            .query_map(args(), |row| {
                Ok((row.get::<_, i64>(0)? as u32, row.get::<_, u32>(1)?))
            })
            .map_err(sql_err("query comment counts"))?;
        for row in rows {
            let (id, count) = row.map_err(sql_err("read comment count row"))?;
            if let Some(record) = by_id.get_mut(&id) {
                record.comment_count = count;
            }
        }
    }
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

/// Full item JSON used by list, info, update and upload.
pub fn item_json(record: &ItemRecord) -> Value {
    json!({
        "id": record.eagle_id,
        "eagleId": record.eagle_id,
        "numericId": record.numeric_id,
        "name": record.name,
        "ext": record.ext,
        "kind": record.kind,
        "size": record.size,
        "width": record.width,
        "height": record.height,
        "durationMs": record.duration_ms,
        "imageEdit":record.image_edit,
        "blake3":record.digest,
        "star": record.rating,
        "favourite": record.favourite,
        "seen": record.seen,
        "tags": record.tags,
        "folders": record.folders,
        "folderPositions": record.folder_positions,
        "palettes": record.palettes,
        "annotation": record.annotation.clone().unwrap_or_default(),
        "url": record.url.clone().unwrap_or_default(),
        "commentCount": record.comment_count,
        "modificationTime": record.modified,
        "btime": record.created,
        "isDeleted": record.trashed.is_some(),
    })
}

/// Compact item JSON of `/api/sync/delta`.
fn delta_json(record: &ItemRecord) -> Value {
    json!({
        "id": record.eagle_id,
        "eagleId": record.eagle_id,
        "numericId": record.numeric_id,
        "name": record.name,
        "ext": record.ext,
        "kind": record.kind,
        "size": record.size,
        "width": record.width,
        "height": record.height,
        "durationMs": record.duration_ms,
        "imageEdit":record.image_edit,
        "blake3":record.digest,
        "star": record.rating,
        "favourite": record.favourite,
        "seen": record.seen,
        "tags": record.tags,
        "folders": record.folders,
        "folderPositions": record.folder_positions,
        "palettes": record.palettes,
        "annotation": record.annotation.clone().unwrap_or_default(),
        "url": record.url.clone().unwrap_or_default(),
        "commentCount": record.comment_count,
        "modifiedAt": record.modified,
        "createdAt": record.created,
        "trashed": record.trashed.is_some(),
    })
}

/// Item JSON for one numeric id.
pub fn item_json_by_id(db: &PhoenixDb, id: u32) -> Result<Value, ApiError> {
    let records = load_records(db, &[id])?;
    records
        .first()
        .map(item_json)
        .ok_or_else(|| ApiError::not_found(format!("item {id} not found")))
}

// ---------------------------------------------------------------------------------------------
// Application / library / folders
// ---------------------------------------------------------------------------------------------

/// `GET /api/application/info`
pub async fn application_info() -> Json<Value> {
    success(json!({
        "version": API_VERSION,
        "buildVersion": BUILD_VERSION,
        "platform": std::env::consts::OS,
        "app": APP_NAME,
    }))
}

struct LibraryInfoContext {
    boot_id: u64,
    epoch: u64,
    db_rev: u64,
    cfg_hash: u64,
    read_only: bool,
    variant: &'static str,
    discovery_name: Option<String>,
    unlock_bits: u64,
    etag: String,
    locked_cache_key: crate::state::DirectoryCacheKey,
}

impl LibraryInfoContext {
    fn build(state: &DaemonState, mobile: bool, session_id: Option<u64>) -> Result<Self, ApiError> {
        // The name the desktop advertises over Bonjour (`server.json`); null while it uses the
        // generated "Suzaku <id>". It is configured on the desktop: there is no rename route.
        let discovery_name = state
            .data_dir
            .as_deref()
            .and_then(|dir| crate::server::ServerConfig::load(dir).discovery_name)
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        let (boot_id, epoch, db_rev) = state.directory_version().map_err(storage)?;
        let cfg_hash = discovery_name.as_deref().map_or(0u64, |name| {
            let digest = blake3::hash(name.as_bytes());
            u64::from_le_bytes(
                digest.as_bytes()[..8]
                    .try_into()
                    .expect("blake3 digest has at least 8 bytes"),
            )
        });
        let read_only = read_only_mode(state);
        let variant = match (mobile, read_only) {
            (true, false) => "m1",
            (false, false) => "m0",
            (true, true) => "m1r",
            (false, true) => "m0r",
        };
        let unlock_bits = state.session_unlock_etag_bits(session_id);
        let etag = format!(
            "W/\"{boot_id:016x}-lib-{variant}-{epoch:x}-{db_rev:x}-{cfg_hash:x}-{unlock_bits:x}\""
        );
        let locked_cache_key = crate::state::DirectoryCacheKey {
            variant: if mobile {
                crate::state::DirectoryCacheVariant::LibraryMobile
            } else {
                crate::state::DirectoryCacheVariant::LibraryBasic
            },
            epoch,
            db_rev,
            cfg_hash,
            read_only,
        };
        Ok(Self {
            boot_id,
            epoch,
            db_rev,
            cfg_hash,
            read_only,
            variant,
            discovery_name,
            unlock_bits,
            etag,
            locked_cache_key,
        })
    }

    fn etag_for_unlock_bits(&self, unlock_bits: u64) -> String {
        format!(
            "W/\"{:016x}-lib-{}-{:x}-{:x}-{:x}-{:x}\"",
            self.boot_id, self.variant, self.epoch, self.db_rev, self.cfg_hash, unlock_bits
        )
    }
}

/// Pre-warms the default locked-view `GET /api/library/info?mobile=1` (`session_id = 0`)
/// directory cache entry (serialized JSON + pre-compressed gzip) for the current `readOnlyMode`,
/// so the very first phone connect answers from RAM.
pub fn prewarm_mobile_directory(state: &DaemonState) -> Result<usize, ApiError> {
    let ctx = LibraryInfoContext::build(state, true, None)?;
    let etag = ctx.etag.clone();
    let payload = state
        .directory_cache
        .get_or_build(ctx.locked_cache_key, || {
            build_library_info_payload(
                state,
                true,
                ctx.read_only,
                ctx.discovery_name,
                etag,
                None,
                None,
            )
        })?;
    Ok(payload.json.len())
}

/// Builds a serialized (and optionally gzip-compressed) `/api/library/info` payload.
///
/// Security invariant: when `unlocked_session` is `None` (used for the shared `DirectoryCache`),
/// this ALWAYS serializes strictly locked metadata (`&HashSet::new()`) and NEVER re-reads
/// mutable session unlock state, so a concurrent unlock on another request can never poison the
/// shared locked cache entry.
fn build_library_info_payload(
    state: &DaemonState,
    mobile: bool,
    read_only: bool,
    discovery_name: Option<String>,
    etag: String,
    unlocked_session: Option<(u64, &LibraryInfoContext)>,
    #[cfg(test)] before_unlock_hook: Option<&dyn Fn()>,
    #[cfg(not(test))] _before_unlock_hook: Option<()>,
) -> Result<crate::state::CachedDirectoryPayload, ApiError> {
    let db = read_db(state)?;
    let lock_snap = state.folder_lock_snapshot(&db).map_err(storage)?;
    let lock_generation = lock_snap.lock_generation.clone();
    // Compute the unlocked set up front ONLY for unlocked sessions; when `unlocked_session` is
    // `None` (shared locked `DirectoryCache`), NEVER read mutable session state.
    let (unlocked, final_etag) = match unlocked_session {
        Some((sid, ctx)) => {
            let unlocked =
                state.unlocked_folders_for_session(Some(sid), &lock_snap.verifier_fingerprints);
            // Compute the ETag unlock fingerprint directly from the snapshotted `unlocked` set so
            // the emitted ETag and serialized body are always atomically consistent.
            let post_unlock_bits =
                DaemonState::unlock_etag_bits_for_set(&unlocked, &lock_snap.verifier_fingerprints);
            (unlocked, ctx.etag_for_unlock_bits(post_unlock_bits))
        }
        None => (HashSet::new(), etag),
    };
    let locked_ids = if lock_snap.all_protected_ids.is_empty() {
        Vec::new()
    } else if unlocked.is_empty() {
        lock_snap.all_protected_ids.clone()
    } else {
        phoenix_core::folder_lock::locked_folder_ids(&lock_snap.protected_chains, &unlocked)
    };
    let view = snapshot(&db)?;
    let metadata = |key: &str| -> Result<Value, ApiError> {
        if !mobile {
            return Ok(Value::Null);
        }
        let raw: Option<String> = db
            .conn()
            .query_row("SELECT value FROM schema_meta WHERE key=?1", [key], |row| {
                row.get(0)
            })
            .optional()
            .map_err(sql_err("read library presets"))?;
        // Preserve the desktop JSON verbatim. Never rewrite another client's definitions.
        Ok(raw
            .and_then(|v| serde_json::from_str::<Value>(&v).ok())
            .unwrap_or(Value::Null))
    };
    let root = read_library_root(&db)?;
    let backup_id = backup_library_id(&db)?;
    let (mut folders, mut covers) = if mobile {
        folders_with_covers(&db)?
    } else {
        (db.list_folders().map_err(storage)?, HashMap::new())
    };
    adjust_folders_for_locked_items(
        &db,
        &mut folders,
        mobile.then_some(&mut covers),
        &locked_ids,
    )?;
    let groups = db.list_tag_groups().map_err(storage)?;
    let vis_tags = visible_tags(&db, &locked_ids)?;
    // One vocabulary read, independent of the number of items and groups; vault-only tags are hidden.
    let mut members: HashMap<_, Vec<String>> = HashMap::new();
    if !groups.is_empty() {
        for tag in &vis_tags {
            if let Some(id) = tag.group_id {
                members.entry(id).or_default().push(tag.name.clone());
            }
        }
    }
    let tag_parents: serde_json::Map<String, Value> = if mobile {
        let id_to_name: HashMap<TagId, &str> =
            vis_tags.iter().map(|t| (t.id, t.name.as_str())).collect();
        vis_tags
            .iter()
            .filter_map(|t| {
                let parent_name = t.parent_id.and_then(|pid| id_to_name.get(&pid).copied())?;
                Some((t.name.clone(), Value::String(parent_name.to_string())))
            })
            .collect()
    } else {
        serde_json::Map::new()
    };
    let total_items = count_visible_items(&db, &locked_ids)?;
    let total_tags: i64 = i64::try_from(vis_tags.len()).unwrap_or(0);
    let smart_folders = metadata("suzaku_smart_folders")?;
    let actions = metadata("actions_json")?;
    let colors = metadata("folder_colors_json")?;
    drop(view);
    drop(db);

    #[cfg(test)]
    if let Some(hook) = before_unlock_hook {
        hook();
    }

    let mut folder_json =
        folders_json_with_covers_for_session_mode(&folders, &covers, &unlocked, mobile);
    if let Some(colors) = colors.as_object() {
        for (entry, folder) in folder_json.iter_mut().zip(&folders) {
            if let Some(color) = colors.get(&folder.id.0.to_string()).and_then(Value::as_str) {
                entry["color"] = json!(color);
            }
        }
    }
    let group_json: Vec<Value> = groups
        .iter()
        .map(|group| {
            json!({
                "id": group.id.0.to_string(),
                "name": group.name,
                "color": group.color_hex,
                "tags": members.remove(&group.id).unwrap_or_default(),
            })
        })
        .collect();
    let name = root
        .as_deref()
        .and_then(|path| FsPath::new(path).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut data = serde_json::Map::new();
    data.insert("path".into(), json!(root));
    data.insert("name".into(), json!(name));
    data.insert("folders".into(), Value::Array(folder_json));
    if !mobile {
        // Eagle-compat duplicate without tag arrays; mobile only consumes `tagGroups`.
        data.insert(
            "tagsGroups".into(),
            Value::Array(
                group_json
                    .iter()
                    .map(|group| {
                        json!({
                            "id": group["id"], "name": group["name"], "color": group["color"],
                        })
                    })
                    .collect(),
            ),
        );
    }
    data.insert("tagGroups".into(), Value::Array(group_json));
    if mobile {
        data.insert("tagParents".into(), Value::Object(tag_parents));
    }
    data.insert("totalItems".into(), json!(total_items));
    data.insert("lockGeneration".into(), json!(lock_generation));
    data.insert("readOnlyMode".into(), json!(read_only));
    data.insert("mobileSearchVersion".into(), json!(2));
    data.insert("totalTags".into(), json!(total_tags));
    data.insert("mobileDirectory".into(), json!(mobile));
    if mobile {
        data.insert("backupLibraryId".into(), json!(backup_id));
    }
    data.insert("imageEditVersion".into(), json!(1));
    data.insert("extendedImageEdits".into(), json!(true));
    data.insert("similarVersion".into(), json!(1));
    data.insert("listDeltaVersion".into(), json!(1));
    data.insert("batchStatusVersion".into(), json!(1));
    // `POST /api/item/batch-update`: one uniform edit for up to `maxItems` ids.
    data.insert(
        "itemBatchUpdate".into(),
        json!({"version": 1, "maxItems": MAX_BATCH_UPDATE_ITEMS}),
    );
    data.insert("funscriptVersion".into(), json!(1));
    data.insert(
        "imageCopyFormats".into(),
        json!(crate::image_copy::CopyFormat::ADVERTISED),
    );
    data.insert("removeLocation".into(), json!(true));
    data.insert("discoveryName".into(), json!(discovery_name));
    data.insert("smartFolders".into(), smart_folders);
    data.insert("actions".into(), actions);
    data.insert("applicationVersion".into(), json!(API_VERSION));
    // The local tagger's write path (see `tag_api`): provenance on addTags, batch delta,
    // tag create/group/delete, and the pacing that lets the desktop's catalog settle.
    data.insert("tagProvenanceVersion".into(), json!(1));
    data.insert("tagBatchVersion".into(), json!(1));
    data.insert("tagManageVersion".into(), json!(1));
    data.insert(
        "tagWrite".into(),
        json!({
            "version": 1,
            "sourceGuard": true,
            "suggestions": true,
            "receipts": true,
            "maxBatchItems": crate::tag_api::MAX_BATCH_ITEMS,
            "recommendedFlushItems": crate::tag_api::RECOMMENDED_FLUSH_ITEMS,
            "recommendedMinGapMs": crate::tag_api::RECOMMENDED_MIN_GAP_MS,
        }),
    );
    encode_cached_directory_payload(final_etag, Value::Object(data))
}

#[cfg(test)]
pub(crate) fn build_locked_library_info_with_hook_for_test(
    state: &DaemonState,
    mobile: bool,
    hook: &dyn Fn(),
) -> Result<crate::state::CachedDirectoryPayload, ApiError> {
    let ctx = LibraryInfoContext::build(state, mobile, None)?;
    let etag = ctx.etag.clone();
    state
        .directory_cache
        .get_or_build(ctx.locked_cache_key, || {
            build_library_info_payload(
                state,
                mobile,
                ctx.read_only,
                ctx.discovery_name,
                etag,
                None,
                Some(hook),
            )
        })
}

/// `GET /api/library/info`
pub async fn library_info(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let mobile = params.get("mobile").is_some_and(|s| s == "1");
    let accept_gzip = accepts_gzip(&headers);
    let if_none_match: Vec<HeaderValue> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    run_conditional_json(move || {
        let session_id = current_session_id();
        let ctx = LibraryInfoContext::build(&state, mobile, session_id)?;
        if etag_list_matches(&if_none_match, &ctx.etag) {
            return Ok(ConditionalJson::NotModified { etag: ctx.etag });
        }

        // Only default locked views (`unlock_bits == 0`) share the in-memory `DirectoryCache`,
        // passing an empty unlock set directly so concurrent unlocks can never poison the cache.
        // Sessions with active unlock grants build directly without writing to the shared cache.
        let payload = if ctx.unlock_bits == 0 {
            let etag = ctx.etag.clone();
            state
                .directory_cache
                .get_or_build(ctx.locked_cache_key, || {
                    build_library_info_payload(
                        &state,
                        mobile,
                        ctx.read_only,
                        ctx.discovery_name,
                        etag,
                        None,
                        None,
                    )
                })?
        } else {
            let sid = session_id.expect("non-zero unlock_bits implies active session");
            build_library_info_payload(
                &state,
                mobile,
                ctx.read_only,
                ctx.discovery_name.clone(),
                ctx.etag.clone(),
                Some((sid, &ctx)),
                None,
            )?
        };
        Ok(ConditionalJson::Cached {
            payload,
            accept_gzip,
        })
    })
    .await
}

fn folder_external_id(folder: &phoenix_core::Folder) -> String {
    folder
        .eagle_id
        .as_ref()
        .map(|eagle_id| eagle_id.0.clone())
        .unwrap_or_else(|| folder.id.0.to_string())
}

/// Serializes all folders with direct and recursive counts, children and cover item.
///
/// Counts are accumulated bottom-up in one pass over the folders (no recursion, no per-folder
/// query), so tens of thousands of folders are cheap. `recursiveItemCount` is the sum of the direct counts over the
/// subtree: an item filed in two folders of one subtree counts once per folder.
pub fn folders_json(folders: &[phoenix_core::Folder]) -> Vec<Value> {
    folders_json_with_covers_for_session(folders, &HashMap::new(), &HashSet::new())
}

fn folders_json_with_covers_for_session(
    folders: &[phoenix_core::Folder],
    covers: &HashMap<u32, String>,
    unlocked: &HashSet<FolderId>,
) -> Vec<Value> {
    folders_json_with_covers_for_session_mode(folders, covers, unlocked, false)
}

fn folders_json_with_covers_for_session_mode(
    folders: &[phoenix_core::Folder],
    covers: &HashMap<u32, String>,
    unlocked: &HashSet<FolderId>,
    compact_mobile: bool,
) -> Vec<Value> {
    let index_of: HashMap<u32, usize> = folders
        .iter()
        .enumerate()
        .map(|(index, folder)| (folder.id.0, index))
        .collect();
    let external: Vec<String> = folders.iter().map(folder_external_id).collect();

    // Parent links that resolve to a known folder; cycles are cut when ordering.
    let parent_index: Vec<Option<usize>> = folders
        .iter()
        .map(|folder| {
            folder
                .parent_id
                .and_then(|parent| index_of.get(&parent.0).copied())
        })
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); folders.len()];
    for (index, parent) in parent_index.iter().enumerate() {
        if let Some(parent) = parent {
            children[*parent].push(index);
        }
    }

    // Breadth-first order from the roots; a reversed walk visits children before parents.
    let mut order: Vec<usize> = Vec::with_capacity(folders.len());
    let mut visited = vec![false; folders.len()];
    for (index, parent) in parent_index.iter().enumerate() {
        if parent.is_none() {
            visited[index] = true;
            order.push(index);
        }
    }
    let mut cursor = 0;
    while cursor < order.len() {
        let current = order[cursor];
        cursor += 1;
        for child in &children[current] {
            if !visited[*child] {
                visited[*child] = true;
                order.push(*child);
            }
        }
    }
    // Folders caught in a parent cycle are never reached from a root; treat them as roots.
    for (index, seen) in visited.iter_mut().enumerate() {
        if !*seen {
            *seen = true;
            order.push(index);
        }
    }

    let mut recursive: Vec<u64> = folders
        .iter()
        .map(|folder| u64::from(folder.item_count))
        .collect();
    let mut cover: Vec<Option<String>> = folders
        .iter()
        .map(|folder| {
            covers.get(&folder.id.0).cloned().or_else(|| {
                folder.cover_item_id.map(|id| {
                    covers
                        .get(&id.0)
                        .cloned()
                        .unwrap_or_else(|| id.0.to_string())
                })
            })
        })
        .collect();
    let position: HashMap<usize, usize> = order
        .iter()
        .enumerate()
        .map(|(position, index)| (*index, position))
        .collect();
    let mut protected_subtree: Vec<bool> = folders
        .iter()
        .map(phoenix_core::Folder::is_password_protected)
        .collect();
    let mut locked: Vec<bool> = folders
        .iter()
        .enumerate()
        .map(|(idx, folder)| protected_subtree[idx] && !unlocked.contains(&folder.id))
        .collect();
    for &index in &order {
        if let Some(parent) = parent_index[index]
            && position[&parent] < position[&index]
        {
            if protected_subtree[parent] {
                protected_subtree[index] = true;
            }
            if locked[parent] {
                locked[index] = true;
            }
        }
        if locked[index] {
            recursive[index] = 0;
            cover[index] = None;
        }
    }
    for index in order.iter().rev() {
        if locked[*index] {
            continue;
        }
        let Some(parent) = parent_index[*index] else {
            continue;
        };
        // Skip links back up the order (cycle edges) and locked parents.
        if position[&parent] >= position[index] || locked[parent] {
            continue;
        }
        let add = recursive[*index];
        recursive[parent] += add;
        if cover[parent].is_none() && folders[parent].item_count == 0 {
            cover[parent] = cover[*index].clone();
        }
    }

    folders
        .iter()
        .enumerate()
        .map(|(index, folder)| {
            let id = &external[index];
            let parent = parent_index[index].map(|parent| external[parent].clone());
            let is_locked = locked[index];
            let direct_count = if is_locked { 0 } else { folder.item_count };
            let unseen_count = if is_locked { 0 } else { folder.unseen_count };
            if compact_mobile {
                // Mobile builds its tree from `parentId` and defaults missing zero/false/null
                // fields in `normalizeFolders`, so omitting redundant Eagle-compat keys
                // (`children`, `parent`, `imageCount`, null/default fields) cuts raw JSON by >55%.
                let mut map = serde_json::Map::with_capacity(11);
                map.insert("id".into(), json!(id));
                map.insert("name".into(), json!(folder.name));
                map.insert("numericId".into(), json!(folder.id.0));
                if let Some(desc) = folder.description.as_deref()
                    && !desc.is_empty()
                {
                    map.insert("description".into(), json!(desc));
                }
                if let Some(parent) = parent {
                    map.insert("parentId".into(), json!(parent));
                }
                let child_count = children[index].len();
                if child_count > 0 {
                    map.insert("childCount".into(), json!(child_count));
                }
                // Retain `unseenCount` on index 0 even when 0 so `FoldersScreen.tsx`
                // (`folders.some(f => f.unseenCount !== undefined)`) knows server counts exist.
                if unseen_count > 0 || index == 0 {
                    map.insert("unseenCount".into(), json!(unseen_count));
                }
                if direct_count > 0 {
                    map.insert("itemCount".into(), json!(direct_count));
                }
                if recursive[index] != u64::from(direct_count) {
                    map.insert("recursiveItemCount".into(), json!(recursive[index]));
                }
                if folder.pinned {
                    map.insert("pinned".into(), json!(true));
                }
                if let Some(icon) = folder.icon() {
                    map.insert("icon".into(), json!(icon));
                }
                if let Some(ref cover_id) = cover[index] {
                    map.insert("coverItemId".into(), json!(cover_id));
                }
                if is_locked {
                    map.insert("isLocked".into(), json!(true));
                }
                if protected_subtree[index] {
                    map.insert("isPasswordProtected".into(), json!(true));
                }
                if let Some(tips) = folder.password_tips() {
                    map.insert("passwordTips".into(), json!(tips));
                }
                if folder.modified_at_ms != 0 {
                    map.insert("modificationTime".into(), json!(folder.modified_at_ms));
                }
                Value::Object(map)
            } else {
                let child_ids: Vec<&String> = children[index]
                    .iter()
                    .map(|child| &external[*child])
                    .collect();
                json!({
                    "id": id,
                    "name": folder.name,
                    "numericId": folder.id.0,
                    "description": folder.description,
                    "parent": parent,
                    "parentId": parent,
                    "children": child_ids,
                    "childCount": child_ids.len(),
                    "unseenCount": unseen_count,
                    "imageCount": direct_count,
                    "itemCount": direct_count,
                    "recursiveItemCount": recursive[index],
                    "pinned": folder.pinned,
                    "icon": folder.icon(),
                    "coverItemId": cover[index],
                    "isLocked": is_locked,
                    "isPasswordProtected": protected_subtree[index],
                    "passwordTips": folder.password_tips(),
                    "modificationTime": folder.modified_at_ms,
                })
            }
        })
        .collect()
}

/// All folders plus the external item id of each folder's cover, keyed by folder id.
///
/// One statement resolves every cover (stored cover if active, else the first active direct
/// item); see [`FolderRepository::list_folders_with_covers`]. Folders without one are absent.
pub(crate) fn folders_with_covers(
    db: &PhoenixDb,
) -> Result<(Vec<phoenix_core::Folder>, HashMap<u32, String>), ApiError> {
    let rows = db.list_folders_with_covers().map_err(storage)?;
    let mut covers = HashMap::new();
    let folders = rows
        .into_iter()
        .map(|(folder, cover)| {
            if let Some(cover) = cover {
                covers.insert(folder.id.0, cover.0);
            }
            folder
        })
        .collect();
    Ok((folders, covers))
}

/// `GET /api/folder/list`
pub async fn folder_list(State(state): State<DaemonState>, headers: HeaderMap) -> Response {
    let accept_gzip = accepts_gzip(&headers);
    let if_none_match: Vec<HeaderValue> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    run_conditional_json(move || {
        let session_id = current_session_id();
        let (boot_id, epoch, db_rev) = state.directory_version().map_err(storage)?;
        let unlock_bits = state.session_unlock_etag_bits(session_id);
        let etag = format!("W/\"{boot_id:016x}-folders-{epoch:x}-{db_rev:x}-{unlock_bits:x}\"");
        if etag_list_matches(&if_none_match, &etag) {
            return Ok(ConditionalJson::NotModified { etag });
        }

        // Only default locked views (`unlock_bits == 0`) share `DirectoryCache`, passing an empty
        // unlock set directly so concurrent unlocks can never poison the shared cache.
        let payload = if unlock_bits == 0 {
            let cache_key = crate::state::DirectoryCacheKey {
                variant: crate::state::DirectoryCacheVariant::FolderList,
                epoch,
                db_rev,
                cfg_hash: 0,
                read_only: false,
            };
            state.directory_cache.get_or_build(cache_key, || {
                let db = read_db(&state)?;
                let lock_snap = state.folder_lock_snapshot(&db).map_err(storage)?;
                let view = snapshot(&db)?;
                let (mut folders, mut covers) = folders_with_covers(&db)?;
                adjust_folders_for_locked_items(
                    &db,
                    &mut folders,
                    Some(&mut covers),
                    &lock_snap.all_protected_ids,
                )?;
                drop(view);
                drop(db);
                encode_cached_directory_payload(
                    etag,
                    Value::Array(folders_json_with_covers_for_session(
                        &folders,
                        &covers,
                        &HashSet::new(),
                    )),
                )
            })?
        } else {
            let db = read_db(&state)?;
            let lock_snap = state.folder_lock_snapshot(&db).map_err(storage)?;
            let unlocked =
                state.unlocked_folders_for_session(session_id, &lock_snap.verifier_fingerprints);
            // Compute the ETag bits directly from the exact `unlocked` set used to render the
            // response body so a concurrent unlock/relock cannot tag a locked body with an
            // unlocked ETag (or vice versa), while preserving the pre-read `(boot_id, epoch,
            // db_rev)` snapshot without re-acquiring the DB mutex.
            let post_unlock_bits =
                DaemonState::unlock_etag_bits_for_set(&unlocked, &lock_snap.verifier_fingerprints);
            let locked_ids = if lock_snap.all_protected_ids.is_empty() {
                Vec::new()
            } else if unlocked.is_empty() {
                lock_snap.all_protected_ids.clone()
            } else {
                phoenix_core::folder_lock::locked_folder_ids(&lock_snap.protected_chains, &unlocked)
            };
            let view = snapshot(&db)?;
            let (mut folders, mut covers) = folders_with_covers(&db)?;
            adjust_folders_for_locked_items(&db, &mut folders, Some(&mut covers), &locked_ids)?;
            drop(view);
            drop(db);
            let post_etag =
                format!("W/\"{boot_id:016x}-folders-{epoch:x}-{db_rev:x}-{post_unlock_bits:x}\"");
            encode_cached_directory_payload(
                post_etag,
                Value::Array(folders_json_with_covers_for_session(
                    &folders, &covers, &unlocked,
                )),
            )?
        };
        Ok(ConditionalJson::Cached {
            payload,
            accept_gzip,
        })
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Item list
// ---------------------------------------------------------------------------------------------

/// Sort key of an item page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortField {
    Created,
    Modified,
    Name,
    Rating,
    Size,
    Random,
    Manual,
}

impl SortField {
    fn code(self) -> &'static str {
        match self {
            SortField::Created => "CREATED",
            SortField::Modified => "MODIFIED",
            SortField::Name => "NAME",
            SortField::Rating => "RATING",
            SortField::Size => "SIZE",
            SortField::Random => "RANDOM",
            SortField::Manual => "MANUAL",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        [
            SortField::Created,
            SortField::Modified,
            SortField::Name,
            SortField::Rating,
            SortField::Size,
            SortField::Random,
            SortField::Manual,
        ]
        .into_iter()
        .find(|field| field.code() == code)
    }
}

/// The order of an item query: one field and one direction for every column, with `i.id` last
/// as the tie-break. One direction throughout lets SQLite walk the matching covering index
/// (forwards or backwards) and lets a keyset cursor compare the whole key as a row value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ItemSort {
    field: SortField,
    descending: bool,
    /// Only used by [`SortField::Random`].
    seed: i64,
}

impl ItemSort {
    /// Parses an `orderBy` value (a leading `-` is descending). Unknown keys sort by
    /// modification time, newest first being the default.
    fn parse(order_by: Option<&str>, seed: i64) -> Self {
        let raw = order_by.map(str::trim).filter(|v| !v.is_empty());
        let (descending, key) = match raw {
            None => (true, "MODIFIED".to_string()),
            Some(raw) => match raw.strip_prefix('-') {
                Some(rest) => (true, rest.to_ascii_uppercase()),
                None => (false, raw.to_ascii_uppercase()),
            },
        };
        let field = match key.as_str() {
            "CREATED" | "CREATEDATE" | "BTIME" => SortField::Created,
            "NAME" => SortField::Name,
            "RATING" | "STAR" => SortField::Rating,
            "FILESIZE" | "SIZE" => SortField::Size,
            "RANDOM" => SortField::Random,
            "MANUAL" | "MANUAL_ORDER" | "POSITION" => SortField::Manual,
            _ => SortField::Modified,
        };
        ItemSort {
            field,
            descending,
            seed,
        }
    }

    /// The sort columns before the `i.id` tie-break. Rating ties go by creation time, as on
    /// the desktop, so `idx_items_active_rating_cov` serves the order without a temp B-tree.
    fn columns(&self) -> Vec<String> {
        self.columns_for(false)
    }

    fn columns_for(&self, has_manual_join: bool) -> Vec<String> {
        match self.field {
            SortField::Created => vec!["i.created_at_ms".into()],
            SortField::Modified => vec!["i.modified_at_ms".into()],
            SortField::Name => vec!["i.name".into()],
            SortField::Rating => vec!["i.rating".into(), "i.created_at_ms".into()],
            SortField::Size => vec!["i.size_bytes".into()],
            SortField::Random => vec![format!(
                "((i.id * 2654435761 + {}) % 2147483647)",
                self.seed
            )],
            SortField::Manual => {
                if has_manual_join {
                    vec!["ifo.position".into()]
                } else {
                    vec!["i.created_at_ms".into()]
                }
            }
        }
    }

    fn direction(&self) -> &'static str {
        if self.descending { "DESC" } else { "ASC" }
    }

    /// The `ORDER BY` list (without the keyword).
    #[cfg_attr(not(test), allow(dead_code))]
    fn order_sql(&self) -> String {
        self.order_sql_for(false)
    }

    fn order_sql_for(&self, has_manual_join: bool) -> String {
        let direction = self.direction();
        let mut terms: Vec<String> = self
            .columns_for(has_manual_join)
            .into_iter()
            .map(|column| match self.field {
                SortField::Name => format!("{column} COLLATE NOCASE {direction}"),
                _ => format!("{column} {direction}"),
            })
            .collect();
        terms.push(format!("i.id {direction}"));
        terms.join(", ")
    }

    /// The keyset predicate "after the row whose key is `?first..`": the key values bind from
    /// `?{first + 1}` on, the id last. Name compares with `NOCASE`, spelled out so SQLite can
    /// still seek `idx_items_active_name_cov` (a `COLLATE` inside a row value makes it scan).
    #[cfg_attr(not(test), allow(dead_code))]
    fn after_sql(&self, first: usize) -> String {
        self.after_sql_for(first, false)
    }

    fn after_sql_for(&self, first: usize, has_manual_join: bool) -> String {
        let op = if self.descending { "<" } else { ">" };
        let columns = self.columns_for(has_manual_join);
        let id = first + columns.len() + 1;
        if self.field == SortField::Name {
            let name = first + 1;
            return format!(
                "(i.name COLLATE NOCASE {op}= ?{name} AND \
                 (i.name COLLATE NOCASE {op} ?{name} OR i.id {op} ?{id}))"
            );
        }
        let marks = (1..=columns.len())
            .map(|offset| format!("?{}", first + offset))
            .collect::<Vec<_>>()
            .join(", ");
        format!("(({}, i.id) {op} ({marks}, ?{id}))", columns.join(", "))
    }
}

/// Where a keyset page starts: the sort it was made for and the last row's key and id.
#[derive(Clone, Debug, PartialEq)]
struct ItemCursor {
    sort: ItemSort,
    key: Vec<SqlValue>,
    id: i64,
}

impl ItemCursor {
    /// Opaque URL-safe token. Clients pass it back unchanged and never parse it.
    fn encode(&self) -> String {
        let key: Vec<Value> = self
            .key
            .iter()
            .map(|value| match value {
                SqlValue::Integer(v) => json!(v),
                SqlValue::Text(v) => json!(v),
                SqlValue::Real(v) => json!(v),
                _ => Value::Null,
            })
            .collect();
        let token = json!({
            "v": 1,
            "f": self.sort.field.code(),
            "d": self.sort.descending,
            "s": self.sort.seed,
            "k": key,
            "i": self.id,
        });
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token.to_string())
    }

    fn decode(raw: &str) -> Result<Self, ApiError> {
        let invalid = || ApiError::bad_request("invalid cursor");
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw.trim())
            .map_err(|_| invalid())?;
        let token: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if token["v"] != json!(1) {
            return Err(invalid());
        }
        let field = token["f"]
            .as_str()
            .and_then(SortField::from_code)
            .ok_or_else(invalid)?;
        let sort = ItemSort {
            field,
            descending: token["d"].as_bool().ok_or_else(invalid)?,
            seed: token["s"].as_i64().ok_or_else(invalid)?,
        };
        let key = token["k"].as_array().ok_or_else(invalid)?;
        if key.len() != sort.columns().len() {
            return Err(invalid());
        }
        let key = key
            .iter()
            .map(|value| match (field, value) {
                (SortField::Name, Value::String(text)) => Ok(SqlValue::Text(text.clone())),
                (SortField::Name, _) => Err(invalid()),
                (_, value) => value.as_i64().map(SqlValue::Integer).ok_or_else(invalid),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let id = token["i"].as_i64().ok_or_else(invalid)?;
        Ok(ItemCursor { sort, key, id })
    }
}

/// `GET /api/item/list`
///
/// Paging is `limit` + `offset` and answers a bare array of items. Opt-in keyset paging: pass
/// `cursor` (empty for the first page) instead of `offset` and the answer is
/// `{ "items": [...], "nextCursor": "<token>" | null }`; send `nextCursor` back unchanged with
/// the same filter and order for the next page. With an indexed order a cursor page seeks
/// straight to its first row, where an offset page re-reads every row before it (RANDOM and
/// unindexed filters still scan). A cursor made for another order (or
/// another RANDOM `seed`) is a 400, and so is a cursor together with a non-zero offset.
pub async fn item_list(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    run_json(move || item_list_impl(&state, &params)).await
}

fn item_list_impl(
    state: &DaemonState,
    params: &HashMap<String, String>,
) -> Result<Value, ApiError> {
    // Opt-in keyset paging: `cursor` (empty for the first page) answers
    // `{ items, nextCursor }` instead of the bare array.
    let cursor = match params.get("cursor") {
        None => None,
        Some(raw) if raw.trim().is_empty() => Some(None),
        Some(raw) => Some(Some(ItemCursor::decode(raw)?)),
    };
    // Phoenix keeps selection client-side; Eagle's `selected` filter has no server equivalent.
    if parse_bool(params, "selected") == Some(true) {
        return Ok(match cursor {
            None => json!([]),
            Some(_) => json!({ "items": [], "nextCursor": null }),
        });
    }
    let limit = params
        .get("limit")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(LIST_DEFAULT_LIMIT)
        .clamp(1, LIST_MAX_LIMIT);
    let offset = params
        .get("offset")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if cursor.is_some() && offset != 0 {
        return Err(ApiError::bad_request(
            "use either cursor or offset, not both",
        ));
    }

    let session_id = current_session_id();
    let db = read_db(state)?;
    let view = snapshot(&db)?;
    let (ids, next) = match cursor {
        None => (
            query_item_ids_in(state, &db, session_id, params, limit, offset)?,
            None,
        ),
        Some(after) => {
            let (ids, next) =
                query_item_ids_after_in(Some(state), &db, session_id, params, limit, after)?;
            (ids, Some(next))
        }
    };
    let records = load_records(&db, &ids)?;
    drop(view);
    drop(db);
    let items = Value::Array(records.iter().map(item_json).collect());
    Ok(match next {
        None => items,
        Some(next) => json!({
            "items": items,
            "nextCursor": next.map(|cursor| cursor.encode()),
        }),
    })
}

/// A vocabulary table that a structured search names rows of.
#[derive(Clone, Copy)]
enum NamedTable {
    Tags,
    Folders,
}

/// Ids of the `tags` or `folders` rows named `name`, ignoring case.
///
/// An ASCII name (what people type for `tag:` and `folder:`) is one SQL comparison over the
/// names only, the same `COLLATE NOCASE` match the desktop search uses, instead of loading the
/// whole vocabulary. A non-ASCII name keeps Unicode case folding (`Été` finds `été`), which
/// `NOCASE` does not do.
fn ids_named(db: &PhoenixDb, table: NamedTable, name: &str) -> Result<Vec<i64>, ApiError> {
    let (exact, all) = match table {
        NamedTable::Tags => (
            "SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE",
            "SELECT id, name FROM tags",
        ),
        NamedTable::Folders => (
            "SELECT id FROM folders WHERE name = ?1 COLLATE NOCASE",
            "SELECT id, name FROM folders",
        ),
    };
    let mut ids = Vec::new();
    if name.is_ascii() {
        let mut stmt = db
            .conn()
            .prepare_cached(exact)
            .map_err(sql_err("prepare name lookup"))?;
        let rows = stmt
            .query_map([name], |row| row.get::<_, i64>(0))
            .map_err(sql_err("look up name"))?;
        for row in rows {
            ids.push(row.map_err(sql_err("read name row"))?);
        }
        return Ok(ids);
    }
    let folded = name.to_lowercase();
    let mut stmt = db
        .conn()
        .prepare_cached(all)
        .map_err(sql_err("prepare names"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sql_err("read names"))?;
    for row in rows {
        let (id, candidate) = row.map_err(sql_err("read name row"))?;
        if candidate.to_lowercase() == folded {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Exact-case tag id lookup for `/api/item/list?tags=...` (`tags.name` is `UNIQUE`).
fn exact_tag_id(db: &PhoenixDb, name: &str) -> Result<Option<i64>, ApiError> {
    let mut stmt = db
        .conn()
        .prepare_cached("SELECT id FROM tags WHERE name = ?1")
        .map_err(sql_err("prepare exact tag lookup"))?;
    stmt.query_row([name], |row| row.get::<_, i64>(0))
        .optional()
        .map_err(sql_err("look up exact tag"))
}

/// Stop probing a candidate list once it is too broad to force an index choice.
const SELECTIVITY_CAP: i64 = 4096;

/// The most candidates a probe may find and still drive rowid seeks.
///
/// A count reads every match whatever the plan, so any list under the cap beats a filtered
/// scan. A page drives by rowid only when every candidate fits in the rows it needs: it then
/// reads no more matches than an ordered walk must pass before it can stop. A longer list can
/// lose to the walk, which stops early when matches are common or among the first rows in
/// sort order, so such a page keeps the walk.
fn probe_cap(usage: &FilterUse) -> i64 {
    match usage {
        FilterUse::Page(wanted) => i64::try_from(*wanted)
            .unwrap_or(i64::MAX)
            .clamp(1, SELECTIVITY_CAP),
        FilterUse::Count => SELECTIVITY_CAP,
        FilterUse::Window => 0,
    }
}

/// Stop when we reach the cap, including duplicate folder memberships and comment hits.
/// The subquery reuses the filter's numbered parameters, including any gaps.
fn selective_candidates(
    db: &PhoenixDb,
    prefix: &str,
    candidates: &str,
    args: &[SqlValue],
    cap: i64,
) -> Result<bool, ApiError> {
    let sql = format!("{prefix}SELECT NOT EXISTS(SELECT 1 FROM ({candidates}) LIMIT 1 OFFSET ?)");
    let offset = SqlValue::Integer(cap - 1);
    let params = rusqlite::params_from_iter(args.iter().chain([&offset]));
    db.conn()
        .prepare_cached(&sql)
        .and_then(|mut stmt| stmt.query_row(params, |r| r.get(0)))
        .map_err(sql_err("probe item filter selectivity"))
}

/// Upper-bounded count of confirmed `item_tags` rows for one required tag group.
///
/// Uses `idx_item_tags_tag (tag_id, suggested, item_id)` with an inner `LIMIT` so estimating
/// selectivity across common tags stays sub-millisecond even when a tag spans 500k+ items.
fn confirmed_tag_group_count(db: &PhoenixDb, tag_ids: &[i64], limit: i64) -> Result<i64, ApiError> {
    if tag_ids.len() == 1 {
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT COUNT(*) FROM (\
                   SELECT 1 FROM item_tags WHERE tag_id = ?1 AND suggested = 0 LIMIT ?2\
                 )",
            )
            .map_err(sql_err("prepare tag selectivity probe"))?;
        return stmt
            .query_row([tag_ids[0], limit], |row| row.get(0))
            .map_err(sql_err("probe tag selectivity"));
    }
    let marks = placeholders(0, tag_ids.len());
    let sql = format!(
        "SELECT COUNT(*) FROM (\
           SELECT 1 FROM item_tags WHERE suggested = 0 AND tag_id IN ({marks}) LIMIT ?{}\
         )",
        tag_ids.len() + 1
    );
    let mut args: Vec<SqlValue> = tag_ids.iter().copied().map(SqlValue::Integer).collect();
    args.push(SqlValue::Integer(limit));
    db.conn()
        .query_row(&sql, rusqlite::params_from_iter(args), |row| row.get(0))
        .map_err(sql_err("probe multi-id tag selectivity"))
}

/// Outcome of emitting ANDed confirmed-tag inclusion clauses.
enum IncludeTagDrive {
    /// No positive tag filter was requested.
    None,
    /// At least one required tag group has zero confirmed items (query is provably empty).
    Empty,
    /// The driving tag group matches fewer than [`SELECTIVITY_CAP`] items, so SQLite should
    /// drive `items` from `INTEGER PRIMARY KEY` via the `LIST SUBQUERY` rather than walking a
    /// full-library active covering sort index when `sqlite_stat1` is missing or stale.
    Selective,
    /// Every required tag group matches at least [`SELECTIVITY_CAP`] items.
    Broad,
}

/// Emits ANDed confirmed-tag inclusion clauses.
///
/// Drives the most selective tag group via `i.id IN (SELECT item_id FROM item_tags ...)` so
/// SQLite seeks `idx_item_tags_tag`, and verifies any remaining groups via primary-key
/// `EXISTS` on `(item_id, tag_id)` to avoid materializing multiple large `LIST SUBQUERY`
/// hash tables. Returns [`IncludeTagDrive::Empty`] when a tag query can be proven empty up front.
fn push_include_tag_clauses(
    db: &PhoenixDb,
    sql: &mut String,
    args: &mut Vec<SqlValue>,
    groups: Vec<Vec<i64>>,
) -> Result<IncludeTagDrive, ApiError> {
    if groups.is_empty() {
        return Ok(IncludeTagDrive::None);
    }
    let mut unique_groups: Vec<Vec<i64>> = Vec::with_capacity(groups.len());
    for mut group in groups {
        group.sort_unstable();
        group.dedup();
        if !unique_groups.contains(&group) {
            unique_groups.push(group);
        }
    }

    let mut best_idx = 0;
    let mut best_count = SELECTIVITY_CAP;
    for (idx, group) in unique_groups.iter().enumerate() {
        let probe_limit = if idx == 0 {
            SELECTIVITY_CAP
        } else {
            best_count
        };
        let count = confirmed_tag_group_count(db, group, probe_limit)?;
        if count == 0 {
            return Ok(IncludeTagDrive::Empty);
        }
        if idx == 0 || count < best_count {
            best_idx = idx;
            best_count = count;
        }
    }
    let drive_idx = best_idx;

    let drive = &unique_groups[drive_idx];
    if drive.len() == 1 {
        args.push(SqlValue::Integer(drive[0]));
        sql.push_str(&format!(
            " AND i.id IN (SELECT item_id FROM item_tags WHERE suggested = 0 AND tag_id = ?{})",
            args.len()
        ));
    } else {
        let marks = placeholders(args.len(), drive.len());
        args.extend(drive.iter().copied().map(SqlValue::Integer));
        sql.push_str(&format!(
            " AND i.id IN (SELECT item_id FROM item_tags WHERE suggested = 0 AND tag_id IN ({marks}))"
        ));
    }

    for (idx, group) in unique_groups.iter().enumerate() {
        if idx == drive_idx {
            continue;
        }
        if group.len() == 1 {
            args.push(SqlValue::Integer(group[0]));
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM item_tags it \
                 WHERE it.item_id = i.id AND it.tag_id = ?{} AND it.suggested = 0)",
                args.len()
            ));
        } else {
            let marks = placeholders(args.len(), group.len());
            args.extend(group.iter().copied().map(SqlValue::Integer));
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM item_tags it \
                 WHERE it.item_id = i.id AND it.suggested = 0 AND it.tag_id IN ({marks}))"
            ));
        }
    }
    Ok(if best_count < SELECTIVITY_CAP {
        IncludeTagDrive::Selective
    } else {
        IncludeTagDrive::Broad
    })
}

/// The `WHERE` part of an item query, shared by the page query and the count.
pub struct ItemFilter {
    prefix: String,
    where_sql: String,
    args: Vec<SqlValue>,
    /// Single direct folder id targeted by the query (when eligible for manual folder order).
    manual_folder_id: Option<i64>,
}

/// Builds the filter for the `item/list` query parameters. `None` means "matches nothing".
pub fn build_item_filter(
    db: &PhoenixDb,
    params: &HashMap<String, String>,
) -> Result<Option<ItemFilter>, ApiError> {
    Ok(plan_item_filter_in(None, db, None, params, FilterUse::Window)?.map(|(filter, _)| filter))
}

/// Like [`build_item_filter`], reusing [`DaemonState`]'s cached folder-lock snapshot.
pub(crate) fn build_item_filter_in(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    params: &HashMap<String, String>,
) -> Result<Option<ItemFilter>, ApiError> {
    Ok(
        plan_item_filter_in(Some(state), db, session_id, params, FilterUse::Window)?
            .map(|(filter, _)| filter),
    )
}

enum FilterUse {
    Page(usize),
    Count,
    Window,
}

/// Uncached fallback used only by unit tests that pass `&PhoenixDb` without [`DaemonState`].
fn locked_folder_ids_from_db(db: &PhoenixDb) -> Result<Vec<FolderId>, ApiError> {
    let mut ids: Vec<FolderId> = phoenix_db::folders::all_protected_folder_ids_in_conn(db.conn())
        .map_err(storage)?
        .into_iter()
        .collect();
    ids.sort_unstable_by_key(|f| f.0);
    Ok(ids)
}

#[cfg(test)]
fn plan_item_filter(
    db: &PhoenixDb,
    params: &HashMap<String, String>,
    usage: FilterUse,
) -> Result<Option<(ItemFilter, &'static str)>, ApiError> {
    plan_item_filter_in(None, db, None, params, usage)
}

fn plan_item_filter_in(
    state: Option<&DaemonState>,
    db: &PhoenixDb,
    session_id: Option<u64>,
    params: &HashMap<String, String>,
    usage: FilterUse,
) -> Result<Option<(ItemFilter, &'static str)>, ApiError> {
    let mut prefix = String::new();
    let mut sql = String::new();
    let mut args: Vec<SqlValue> = Vec::new();
    let mut manual_folder_id: Option<i64> = None;

    let active_only = parse_bool(params, "includeTrashed") != Some(true);
    // Bulk edits already constrain the rowid range. Don't repeat global probes per window.
    let probe = active_only && !matches!(usage, FilterUse::Window);
    let cap = probe_cap(&usage);
    let mut drive_by_id = false;

    let locked_ids = match state {
        Some(state) => state
            .locked_folder_ids_for(db, session_id)
            .map_err(storage)?,
        None => locked_folder_ids_from_db(db)?,
    };
    append_excluded_folders_clause(&mut sql, &mut args, "i.id", &locked_ids);

    let mut extensions_set: HashSet<String> = HashSet::new();
    for raw in split_csv(params.get("ext")) {
        let ext = normalize_ext(&raw);
        if ext.is_empty() {
            continue;
        }
        if ext == "jpg" || ext == "jpeg" {
            extensions_set.insert("jpg".to_string());
            extensions_set.insert("jpeg".to_string());
        } else {
            extensions_set.insert(ext);
        }
    }
    let extensions: Vec<String> = extensions_set.into_iter().collect();
    if !extensions.is_empty() {
        sql.push_str(&format!(
            " AND i.ext IN ({})",
            placeholders(args.len(), extensions.len())
        ));
        args.extend(extensions.into_iter().map(SqlValue::Text));
    }

    if let Some(kind) = params.get("kind") {
        let kind = kind.trim().to_ascii_lowercase().replace('-', "_");
        let kind = match kind.as_str() {
            "image" | "animated_image" | "video" | "other" => kind,
            "animated" | "gif" => "animated_image".to_string(),
            "" => String::new(),
            _ => return Err(ApiError::bad_request(format!("unknown kind `{kind}`"))),
        };
        if !kind.is_empty() {
            sql.push_str(&format!(" AND i.kind = ?{}", args.len() + 1));
            args.push(SqlValue::Text(kind));
        }
    }

    let mut include_tag_groups: Vec<Vec<i64>> = Vec::new();

    // Structured search is opt-in so legacy keyword searches remain literal.
    let dsl = params
        .get("dsl")
        .map(|s| phoenix_core::ParsedQuery::parse_lenient(s));
    if let Some(q) = &dsl {
        use phoenix_core::query::Shape;
        if q.panoramic {
            sql.push_str(
                " AND i.width>0 AND i.height>0 AND CAST(i.width AS INTEGER) >= CAST(i.height AS INTEGER) * 2",
            );
        } else if let Some(shape) = q.shape {
            let op = match shape {
                Shape::Portrait => "<",
                Shape::Landscape => ">",
                Shape::Square => "=",
            };
            sql.push_str(&format!(
                " AND i.width>0 AND i.height>0 AND i.width {op} i.height"
            ));
        }
        // Use the initiating device's local midnight across time zones.
        let bound = |key: &str, value: Option<i64>| {
            value.map(|v| params.get(key).and_then(|s| s.parse().ok()).unwrap_or(v))
        };
        for (value, op) in [
            (bound("afterMs", q.effective_after_ms()), ">="),
            (bound("beforeMs", q.before_ms), "<"),
        ] {
            if let Some(v) = value {
                args.push(SqlValue::Integer(v));
                sql.push_str(&format!(" AND i.created_at_ms {op} ?{}", args.len()));
            }
        }
        if let Some(v) = q.min_rating {
            sql.push_str(&format!(" AND i.rating >= {v}"));
        }
        if let Some(v) = q.max_rating {
            sql.push_str(&format!(" AND i.rating <= {v}"));
        }
        if q.favourite_only {
            sql.push_str(" AND i.favourite=1");
        }
        if q.unseen_only {
            sql.push_str(" AND i.seen=0");
        }
        if q.unsorted_only {
            sql.push_str(" AND NOT EXISTS(SELECT 1 FROM item_folders WHERE item_id=i.id)");
        }
        if q.untagged_only {
            sql.push_str(
                " AND NOT EXISTS(SELECT 1 FROM item_tags WHERE item_id=i.id AND suggested=0)",
            );
        }
        for tag in &q.include_tags {
            let roots = ids_named(db, NamedTable::Tags, tag)?;
            if roots.is_empty() {
                return Ok(None);
            }
            let ids = phoenix_db::tags::list_descendant_tag_ids_for_roots(db.conn(), &roots)
                .map_err(storage)?;
            if ids.is_empty() {
                return Ok(None);
            }
            include_tag_groups.push(ids);
        }
        for tag in &q.exact_include_tags {
            let ids = ids_named(db, NamedTable::Tags, tag)?;
            if ids.is_empty() {
                return Ok(None);
            }
            include_tag_groups.push(ids);
        }
        let mut excluded_tag_ids: Vec<i64> = Vec::new();
        for tag in &q.exclude_tags {
            let roots = ids_named(db, NamedTable::Tags, tag)?;
            if !roots.is_empty() {
                excluded_tag_ids.extend(
                    phoenix_db::tags::list_descendant_tag_ids_for_roots(db.conn(), &roots)
                        .map_err(storage)?,
                );
            }
        }
        for tag in &q.exact_exclude_tags {
            excluded_tag_ids.extend(ids_named(db, NamedTable::Tags, tag)?);
        }
        excluded_tag_ids.sort_unstable();
        excluded_tag_ids.dedup();
        if !excluded_tag_ids.is_empty() {
            let marks = placeholders(args.len(), excluded_tag_ids.len());
            args.extend(excluded_tag_ids.into_iter().map(SqlValue::Integer));
            sql.push_str(&format!(
                " AND NOT EXISTS (SELECT 1 FROM item_tags it \
                 WHERE it.item_id = i.id AND it.suggested = 0 AND it.tag_id IN ({marks}))"
            ));
        }
        if let Some(folder) = &q.folder {
            let ids = ids_named(db, NamedTable::Folders, folder)?;
            if ids.is_empty() {
                return Ok(None);
            }
            if ids.len() == 1 {
                manual_folder_id = Some(ids[0]);
            }
            let marks = placeholders(args.len(), ids.len());
            args.extend(ids.into_iter().map(SqlValue::Integer));
            let candidates = format!(
                "WITH RECURSIVE tree(id) AS (
                SELECT id FROM folders WHERE id IN ({marks})
                UNION SELECT f.id FROM folders f JOIN tree t ON f.parent_id=t.id)
                SELECT item_id FROM item_folders WHERE folder_id IN (SELECT id FROM tree)"
            );
            drive_by_id = probe && selective_candidates(db, "", &candidates, &args, cap)?;
            sql.push_str(&format!(" AND i.id IN ({candidates})"));
        }
        let extensions = q.extension_matches();
        if !extensions.is_empty() {
            // The same spellings as the desktop grid (`jpg` finds `jpeg`), from the one shared
            // list. Every writer stores `ext` through `normalize_ext` (lowercase) and the list
            // is lowercase, so the bare column compares like `lower(i.ext)` while letting
            // `idx_items_active_ext_created` serve the filter.
            sql.push_str(&format!(
                " AND i.ext IN ({})",
                placeholders(args.len(), extensions.len())
            ));
            args.extend(extensions.into_iter().map(SqlValue::Text));
        }
        if !q.kinds.is_empty() {
            sql.push_str(&format!(
                " AND i.kind IN ({})",
                placeholders(args.len(), q.kinds.len())
            ));
            args.extend(
                q.kinds
                    .iter()
                    .map(|kind| SqlValue::Text(kind.as_str().to_string())),
            );
        }
        if q.has_gps.is_some() || q.gps_bbox.is_some() {
            let exif_filter = phoenix_db::exif::ExifSqlFilter {
                has_gps: q.has_gps,
                gps_bbox: q.gps_bbox,
                ..phoenix_db::exif::ExifSqlFilter::default()
            };
            let mut gps_wheres = Vec::new();
            exif_filter.push_item_subquery_sql("i", &mut gps_wheres, &mut args);
            for clause in gps_wheres {
                sql.push_str(" AND ");
                sql.push_str(&clause);
            }
        }
    }
    // Free text of a structured (`dsl`) search, or the legacy `keyword` parameter.
    let free_text = dsl
        .as_ref()
        .and_then(|q| q.text.as_ref())
        .map(|text| (text, true))
        .or_else(|| params.get("keyword").map(|text| (text, false)));
    if let Some((keyword, structured)) = free_text
        .map(|(value, structured)| (value.trim(), structured))
        .filter(|(value, _)| !value.is_empty())
    {
        let tokens: Vec<&str> = keyword.split_whitespace().collect();
        // The trigram index cannot match a token under three characters. A legacy `keyword`
        // query with any short token goes to LIKE as a whole, as it always did (FTS and LIKE
        // cover the same four columns but fold case differently, so splitting such a query would
        // change which items match). A structured search narrows with the index first and checks
        // its short tokens with LIKE on what is left.
        let indexed = structured || tokens.iter().all(|token| token.chars().count() >= 3);
        let (fts_tokens, like_tokens): (Vec<&str>, Vec<&str>) = if indexed {
            tokens
                .iter()
                .copied()
                .partition(|token| token.chars().count() >= 3)
        } else {
            (Vec::new(), tokens)
        };
        if !fts_tokens.is_empty() {
            // Trigram FTS: each token is a quoted phrase (so `"*-:` are literals), AND-ed.
            let expr = fts_tokens
                .iter()
                .map(|token| phoenix_db::search::fts_phrase(token))
                .collect::<Vec<_>>()
                .join(" ");
            // The item's own fields, its comments, or its extracted OCR text (each with its own trigram index).
            let index = args.len() + 1;
            let items = format!("SELECT rowid FROM items_fts WHERE items_fts MATCH ?{index}");
            let comments = phoenix_db::comments::search_subquery(index, false);
            let ocr = phoenix_db::ocr::search_subquery(index, false);
            args.push(SqlValue::Text(expr));
            let candidates = format!("{items} UNION ALL {comments} UNION ALL {ocr}");
            // Only a page probes text. A count with a selective tag reads fewer rows through
            // the separate lists than through one combined list of every text match.
            if probe
                && !drive_by_id
                && matches!(usage, FilterUse::Page(_))
                && selective_candidates(db, "", &candidates, &args, cap)?
            {
                drive_by_id = true;
                sql.push_str(&format!(" AND i.id IN ({candidates})"));
            } else {
                // Separate membership tests let SQLite walk the active sort index and
                // stop at the page limit instead of sorting every broad text match.
                sql.push_str(&format!(
                    " AND (i.id IN ({items}) OR i.id IN ({comments}) OR i.id IN ({ocr}))"
                ));
            }
        }
        for token in like_tokens {
            let index = args.len() + 1;
            sql.push_str(&format!(
                " AND (i.name LIKE ?{index} ESCAPE '\\' \
                   OR COALESCE(i.annotation, '') LIKE ?{index} ESCAPE '\\' \
                   OR COALESCE(i.url, '') LIKE ?{index} ESCAPE '\\' \
                   OR i.tags_text LIKE ?{index} ESCAPE '\\' \
                   OR i.id IN ({}) \
                   OR i.id IN ({}))",
                phoenix_db::comments::search_subquery(index, true),
                phoenix_db::ocr::search_subquery(index, true),
            ));
            args.push(SqlValue::Text(phoenix_db::search::like_pattern(token)));
        }
    }

    // Tag filter is an AND over the requested (confirmed) tag names (including descendants
    // unless `exactTags=true`).
    let exact_tags_param = parse_bool(params, "exactTags") == Some(true);
    let mut seen_exact_tags = HashSet::new();
    for tag in split_csv(params.get("tags")) {
        if !seen_exact_tags.insert(tag.clone()) {
            continue;
        }
        let Some(tag_id) = exact_tag_id(db, &tag)? else {
            return Ok(None);
        };
        if exact_tags_param {
            include_tag_groups.push(vec![tag_id]);
        } else {
            let expanded =
                phoenix_db::tags::list_descendant_tag_ids_for_roots(db.conn(), &[tag_id])
                    .map_err(storage)?;
            include_tag_groups.push(if expanded.is_empty() {
                vec![tag_id]
            } else {
                expanded
            });
        }
    }
    match push_include_tag_clauses(db, &mut sql, &mut args, include_tag_groups)? {
        IncludeTagDrive::Empty => return Ok(None),
        IncludeTagDrive::Selective => drive_by_id = true,
        IncludeTagDrive::None | IncludeTagDrive::Broad => {}
    }
    if parse_bool(params, "untagged") == Some(true) {
        sql.push_str(
            " AND NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id AND it.suggested = 0)",
        );
    }

    let requested_folders = split_csv(params.get("folders"));
    if !requested_folders.is_empty() {
        let mut folder_ids = Vec::new();
        for raw in &requested_folders {
            if let Some(id) = resolve_folder_id(db, raw)? {
                folder_ids.push(id);
            }
        }
        // A folder filter that resolves to nothing can never match an item.
        if folder_ids.is_empty() {
            return Ok(None);
        }
        let include_subfolders = parse_bool(params, "includeSubfolders") == Some(true);
        if !include_subfolders && folder_ids.len() == 1 {
            manual_folder_id = Some(i64::from(folder_ids[0]));
        } else {
            manual_folder_id = None;
        }
        let marks = placeholders(args.len(), folder_ids.len());
        let candidates = if include_subfolders {
            prefix = format!(
                "WITH RECURSIVE sub(id) AS (\
                   SELECT id FROM folders WHERE id IN ({marks}) \
                   UNION \
                   SELECT f.id FROM folders f JOIN sub s ON f.parent_id = s.id) "
            );
            "SELECT item_id FROM item_folders WHERE folder_id IN (SELECT id FROM sub)".to_string()
        } else {
            format!("SELECT item_id FROM item_folders WHERE folder_id IN ({marks})")
        };
        args.extend(
            folder_ids
                .iter()
                .map(|id| SqlValue::Integer(i64::from(*id))),
        );
        if probe && !drive_by_id {
            drive_by_id = selective_candidates(db, &prefix, &candidates, &args, cap)?;
        }
        sql.push_str(&format!(" AND i.id IN ({candidates})"));
    }

    let favourite = parse_bool(params, "favourite").or(parse_bool(params, "favorite"));
    if let Some(favourite) = favourite {
        sql.push_str(&format!(" AND i.favourite = {}", i32::from(favourite)));
    }
    if let Some(unseen) = parse_bool(params, "unseen") {
        // `unseen=true` keeps items not yet seen; `unseen=false` keeps seen ones.
        sql.push_str(&format!(" AND i.seen = {}", i32::from(!unseen)));
    }
    if parse_bool(params, "unrated") == Some(true) {
        sql.push_str(" AND i.rating = 0");
    }
    if let Some(min) = params
        .get("minRating")
        .and_then(|value| value.trim().parse::<u8>().ok())
        .filter(|value| *value > 0)
    {
        sql.push_str(&format!(" AND i.rating >= {}", min.min(5)));
    }
    match params
        .get("orientation")
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("portrait") => sql.push_str(" AND i.width > 0 AND i.height > i.width"),
        Some("landscape") => sql.push_str(" AND i.height > 0 AND i.width > i.height"),
        Some("square") => sql.push_str(" AND i.width > 0 AND i.width = i.height"),
        Some("") | None => {}
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown orientation `{other}`"
            )));
        }
    }
    let mut source = "items i";
    if active_only {
        if drive_by_id {
            // Disqualify partial active sort indexes so a small IN list drives rowid seeks
            // even when planner statistics are missing or stale.
            sql.push_str(" AND +i.trashed_at_ms IS NULL");
        } else {
            sql.push_str(" AND i.trashed_at_ms IS NULL");
            if probe
                && (favourite == Some(true) || dsl.as_ref().is_some_and(|q| q.favourite_only))
                && selective_candidates(
                    db,
                    "",
                    "SELECT id FROM items INDEXED BY idx_items_active_fav \
                     WHERE trashed_at_ms IS NULL AND favourite != 0",
                    &[],
                    cap,
                )?
            {
                // Match the partial index predicate literally. Keep the exact = 1 filter too.
                sql.push_str(" AND i.favourite != 0");
                source = "items i INDEXED BY idx_items_active_fav";
            }
        }
    }
    Ok(Some((
        ItemFilter {
            prefix,
            where_sql: sql,
            args,
            manual_folder_id,
        },
        source,
    )))
}

/// `orderBy` spelling (a leading `-` is descending) of a DSL `sort:` term, direction included.
pub(crate) fn dsl_order(key: phoenix_core::SortKey, dir: phoenix_core::SortDir) -> &'static str {
    use phoenix_core::{SortDir::*, SortKey::*};
    match (key, dir) {
        (CreatedAt, Asc) => "CREATED",
        (CreatedAt, Desc) => "-CREATED",
        (ModifiedAt, Asc) => "MODIFIED",
        (ModifiedAt, Desc) => "-MODIFIED",
        (Name, Asc) => "NAME",
        (Name, Desc) => "-NAME",
        (SizeBytes, Asc) => "SIZE",
        (SizeBytes, Desc) => "-SIZE",
        (Rating, Asc) => "RATING",
        (Rating, Desc) => "-RATING",
        (Random(_), _) => "RANDOM",
        (ManualFolderOrder, Asc) => "MANUAL",
        (ManualFolderOrder, Desc) => "-MANUAL",
    }
}

/// The order a request asks for: a DSL `sort:` term wins over `orderBy`. RANDOM uses `seed`,
/// or the current time when there is none.
fn requested_sort(params: &HashMap<String, String>) -> ItemSort {
    let seed = params
        .get("seed")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(|value| value.rem_euclid(2_147_483_647))
        .unwrap_or_else(|| now_ms().rem_euclid(2_147_483_647));
    let order = params
        .get("dsl")
        .and_then(|expr| phoenix_core::ParsedQuery::parse_lenient(expr).sort)
        .map(|(key, dir)| dsl_order(key, dir))
        .or_else(|| params.get("orderBy").map(String::as_str));
    ItemSort::parse(order, seed)
}

/// One page of the filtered, sorted item query: each row's id and, with `with_key`, its sort
/// key values (for a keyset cursor). `after` starts the page past that row instead of using
/// `offset`.
#[allow(clippy::too_many_arguments)]
fn query_item_rows(
    state: Option<&DaemonState>,
    db: &PhoenixDb,
    session_id: Option<u64>,
    params: &HashMap<String, String>,
    sort: &ItemSort,
    limit: usize,
    offset: usize,
    after: Option<&ItemCursor>,
    with_key: bool,
) -> Result<Vec<(i64, Vec<SqlValue>)>, ApiError> {
    let usage = FilterUse::Page(limit.saturating_add(offset));
    let Some((filter, source)) = plan_item_filter_in(state, db, session_id, params, usage)? else {
        return Ok(Vec::new());
    };
    item_rows(db, filter, source, sort, limit, offset, after, with_key)
}

/// Runs one page of a planned filter over `source` (`items i`, perhaps with an index hint).
#[allow(clippy::too_many_arguments)]
fn item_rows(
    db: &PhoenixDb,
    filter: ItemFilter,
    source: &str,
    sort: &ItemSort,
    limit: usize,
    offset: usize,
    after: Option<&ItemCursor>,
    with_key: bool,
) -> Result<Vec<(i64, Vec<SqlValue>)>, ApiError> {
    let ItemFilter {
        prefix,
        mut where_sql,
        mut args,
        manual_folder_id,
    } = filter;
    let has_manual_join = sort.field == SortField::Manual && manual_folder_id.is_some();
    let from_sql = if let Some(fid) = manual_folder_id.filter(|_| has_manual_join) {
        let idx = args.len() + 1;
        args.push(SqlValue::Integer(fid));
        format!("{source} JOIN item_folders ifo ON ifo.item_id = i.id AND ifo.folder_id = ?{idx}")
    } else {
        source.to_string()
    };
    if let Some(cursor) = after {
        where_sql.push_str(&format!(
            " AND {}",
            sort.after_sql_for(args.len(), has_manual_join)
        ));
        args.extend(cursor.key.iter().cloned());
        args.push(SqlValue::Integer(cursor.id));
    }
    let columns = sort.columns_for(has_manual_join);
    let key_sql = if with_key {
        format!(", {}", columns.join(", "))
    } else {
        String::new()
    };
    let sql = format!(
        "{prefix}SELECT i.id{key_sql} FROM {from_sql} WHERE 1 = 1{where_sql} ORDER BY {} LIMIT ?{} OFFSET ?{}",
        sort.order_sql_for(has_manual_join),
        args.len() + 1,
        args.len() + 2
    );
    args.push(SqlValue::Integer(limit as i64));
    args.push(SqlValue::Integer(offset as i64));

    let mut statement = db
        .conn()
        .prepare(&sql)
        .map_err(sql_err("prepare item list"))?;
    let key_count = if with_key { columns.len() } else { 0 };
    let rows = statement
        .query_map(rusqlite::params_from_iter(args), |row| {
            let mut key = Vec::with_capacity(key_count);
            for index in 0..key_count {
                key.push(row.get::<_, SqlValue>(index + 1)?);
            }
            Ok((row.get::<_, i64>(0)?, key))
        })
        .map_err(sql_err("query item list"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(sql_err("read item list row"))
}

/// Runs the filtered/sorted item query and returns the matching numeric ids.
pub fn query_item_ids(
    db: &PhoenixDb,
    params: &HashMap<String, String>,
    limit: usize,
    offset: usize,
) -> Result<Vec<u32>, ApiError> {
    let sort = requested_sort(params);
    let rows = query_item_rows(None, db, None, params, &sort, limit, offset, None, false)?;
    Ok(rows.into_iter().map(|(id, _)| id as u32).collect())
}

pub(crate) fn query_item_ids_in(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    params: &HashMap<String, String>,
    limit: usize,
    offset: usize,
) -> Result<Vec<u32>, ApiError> {
    let sort = requested_sort(params);
    let rows = query_item_rows(
        Some(state),
        db,
        session_id,
        params,
        &sort,
        limit,
        offset,
        None,
        false,
    )?;
    Ok(rows.into_iter().map(|(id, _)| id as u32).collect())
}

/// One keyset page: the ids after `cursor` (from the start when `None`) and the cursor of the
/// next page, `None` once nothing is left. A cursor made for another sort is refused, since
/// its key values would mean something else.
#[cfg(test)]
fn query_item_ids_after(
    db: &PhoenixDb,
    params: &HashMap<String, String>,
    limit: usize,
    cursor: Option<ItemCursor>,
) -> Result<(Vec<u32>, Option<ItemCursor>), ApiError> {
    query_item_ids_after_in(None, db, None, params, limit, cursor)
}

fn query_item_ids_after_in(
    state: Option<&DaemonState>,
    db: &PhoenixDb,
    session_id: Option<u64>,
    params: &HashMap<String, String>,
    limit: usize,
    cursor: Option<ItemCursor>,
) -> Result<(Vec<u32>, Option<ItemCursor>), ApiError> {
    let requested = requested_sort(params);
    let sort = match &cursor {
        None => requested,
        Some(cursor) => {
            let explicit_seed = params.contains_key("seed")
                && cursor.sort.field == SortField::Random
                && requested.seed != cursor.sort.seed;
            if requested.field != cursor.sort.field
                || requested.descending != cursor.sort.descending
                || explicit_seed
            {
                return Err(ApiError::bad_request(
                    "cursor was made for a different sort order",
                ));
            }
            cursor.sort
        }
    };
    // One row more than the page tells whether there is a next page.
    let mut rows = query_item_rows(
        state,
        db,
        session_id,
        params,
        &sort,
        limit + 1,
        0,
        cursor.as_ref(),
        true,
    )?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = match rows.last() {
        Some((id, key)) if more => Some(ItemCursor {
            sort,
            key: key.clone(),
            id: *id,
        }),
        _ => None,
    };
    Ok((rows.into_iter().map(|(id, _)| id as u32).collect(), next))
}

/// Number of items matching the same filter parameters (ignores paging and ordering).
pub fn count_matching_items(
    db: &PhoenixDb,
    params: &HashMap<String, String>,
) -> Result<u64, ApiError> {
    let Some((filter, source)) = plan_item_filter_in(None, db, None, params, FilterUse::Count)?
    else {
        return Ok(0);
    };
    count_rows(db, filter, source)
}

pub(crate) fn count_matching_items_in(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    params: &HashMap<String, String>,
) -> Result<u64, ApiError> {
    let Some((filter, source)) =
        plan_item_filter_in(Some(state), db, session_id, params, FilterUse::Count)?
    else {
        return Ok(0);
    };
    count_rows(db, filter, source)
}

fn count_rows(db: &PhoenixDb, filter: ItemFilter, source: &str) -> Result<u64, ApiError> {
    let sql = format!(
        "{}SELECT COUNT(*) FROM {source} WHERE 1 = 1{}",
        filter.prefix, filter.where_sql
    );
    db.conn()
        .query_row(&sql, rusqlite::params_from_iter(filter.args), |row| {
            row.get::<_, i64>(0)
        })
        .map(|count| count as u64)
        .map_err(sql_err("count items"))
}

/// Serializes extracted camera EXIF metadata into the camelCase `exif` object returned by
/// `GET /api/item/info`. Returns `None` when no EXIF fields are present.
pub(crate) fn camera_exif_json(exif: &phoenix_media::exif_meta::CameraExif) -> Option<Value> {
    if exif.is_empty() {
        return None;
    }
    let mut map = serde_json::Map::new();
    if let Some(make) = &exif.make {
        map.insert("make".into(), Value::String(make.clone()));
    }
    if let Some(model) = &exif.model {
        map.insert("model".into(), Value::String(model.clone()));
    }
    if let Some(camera) = exif.camera_label() {
        map.insert("camera".into(), Value::String(camera));
    }
    if let Some(lens) = &exif.lens_model {
        map.insert("lensModel".into(), Value::String(lens.clone()));
    }
    if let Some(iso) = exif.iso {
        map.insert("iso".into(), json!(iso));
    }
    if let Some(ap) = exif.aperture.filter(|v| v.is_finite()) {
        map.insert("aperture".into(), json!(ap));
    }
    if let Some(label) = exif.aperture_label() {
        map.insert("apertureLabel".into(), Value::String(label));
    }
    if let Some(fl) = exif.focal_length_mm.filter(|v| v.is_finite()) {
        map.insert("focalLengthMm".into(), json!(fl));
    }
    if let Some(fl35) = exif.focal_length_35mm {
        map.insert("focalLength35mm".into(), json!(fl35));
    }
    if let Some(label) = exif.focal_length_label() {
        map.insert("focalLengthLabel".into(), Value::String(label));
    }
    if let Some(exp) = exif.exposure_secs.filter(|v| v.is_finite()) {
        map.insert("exposureSecs".into(), json!(exp));
    }
    if let Some(label) = exif.exposure_display() {
        map.insert("exposureLabel".into(), Value::String(label));
    }
    if let Some(taken) = &exif.taken_at {
        map.insert("takenAt".into(), Value::String(taken.clone()));
    }
    if let Some((lat, lon)) = exif.gps_coords() {
        map.insert("gpsLatitude".into(), json!(lat));
        map.insert("gpsLongitude".into(), json!(lon));
        if let Some(alt) = exif.gps_altitude_m.filter(|v| v.is_finite()) {
            map.insert("gpsAltitudeM".into(), json!(alt));
        }
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

fn exif_row_to_camera_exif(
    row: &phoenix_db::exif::ItemExifRow,
) -> Option<phoenix_media::exif_meta::CameraExif> {
    if !row.has_exif {
        return None;
    }
    let meta = phoenix_media::exif_meta::CameraExif {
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
    };
    (!meta.is_empty()).then_some(meta)
}

pub(crate) fn probe_exif_row_for_file(
    item_id: ItemId,
    path: &std::path::Path,
    indexed_at_ms: i64,
) -> Option<phoenix_db::exif::ItemExifRow> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    // A read error is not "no EXIF": leave the item unindexed so it is probed again.
    if !phoenix_media::exif_meta::is_readable(path) {
        return None;
    }
    let parsed = phoenix_media::exif_meta::read_camera_exif(path);
    Some(match parsed {
        Some(exif) if !exif.is_empty() => phoenix_db::exif::ItemExifRow {
            item_id,
            file_mtime_ns: mtime_ns,
            file_size: meta.len(),
            has_exif: true,
            camera_make: exif.make.clone(),
            camera_model: exif.model.clone(),
            camera_label: exif.camera_label(),
            lens_model: exif.lens_model.clone(),
            iso: exif.iso,
            aperture: exif.aperture,
            focal_length_mm: exif.focal_length_mm,
            focal_length_35mm: exif.focal_length_35mm,
            exposure_secs: exif.exposure_secs,
            exposure_label: exif.exposure_display(),
            taken_at: exif.taken_at.clone(),
            gps_lat: exif.gps_latitude,
            gps_lon: exif.gps_longitude,
            gps_alt_m: exif.gps_altitude_m,
            gps_probed: true,
            indexed_at_ms,
        },
        _ => {
            phoenix_db::exif::ItemExifRow::empty_probe(item_id, mtime_ns, meta.len(), indexed_at_ms)
        }
    })
}

fn file_mtime_and_size(path: &std::path::Path) -> Option<(i64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    Some((mtime_ns, meta.len()))
}

pub(crate) fn load_item_exif_for_info(
    state: &DaemonState,
    db: &PhoenixDb,
    item_id: ItemId,
) -> Result<Option<Value>, ApiError> {
    let cached = phoenix_db::exif::get_item_exif(db.conn(), item_id).map_err(storage)?;
    let original_path = db
        .lookup_item_media(&item_id.0.to_string(), LIBRARY_ROOT_META_KEY)
        .map_err(storage)?
        .filter(|found| {
            found.media.kind == MediaKind::Image
                && phoenix_db::exif::is_exif_capable_ext(&found.media.ext)
        })
        .and_then(|found| {
            let dirs = item_dirs(state, &found.media.eagle_id, found.meta_value.as_deref()).ok()?;
            dirs.iter()
                .find_map(|dir| crate::original::find_original(dir, &found.media))
        });

    if let Some(row) = cached {
        if let Some(ref path) = original_path
            && let Some((mtime_ns, file_size)) = file_mtime_and_size(path)
            && (mtime_ns != row.file_mtime_ns || file_size != row.file_size || !row.gps_probed)
        {
            return Ok(
                phoenix_media::exif_meta::read_camera_exif(path).and_then(|m| camera_exif_json(&m))
            );
        }
        return Ok(exif_row_to_camera_exif(&row).and_then(|m| camera_exif_json(&m)));
    }
    let Some(path) = original_path else {
        return Ok(None);
    };
    Ok(phoenix_media::exif_meta::read_camera_exif(&path).and_then(|m| camera_exif_json(&m)))
}

/// `GET /api/item/info?id=`
pub async fn item_info(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    run_json(move || {
        let raw = params
            .get("id")
            .map(String::as_str)
            .ok_or_else(|| ApiError::bad_request("missing id"))?;
        let db = read_db(&state)?;
        let _view = snapshot(&db)?;
        let id = resolve_item_id(&db, raw)?
            .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
        ensure_item_visible_or_not_found(&state, &db, current_session_id(), ItemId(id), raw)?;
        let mut item = item_json_by_id(&db, id)?;
        // Eagle's item info carries its comments; so does ours (region, time and item notes).
        let comments =
            phoenix_db::comments::list_comments(db.conn(), ItemId(id)).map_err(storage)?;
        let exif = load_item_exif_for_info(&state, &db, ItemId(id))?;
        let ocr = phoenix_db::ocr::get_item_ocr(db.conn(), ItemId(id)).map_err(storage)?;
        if let Value::Object(map) = &mut item {
            map.insert(
                "comments".into(),
                Value::Array(
                    comments
                        .iter()
                        .map(crate::comment_api::comment_json)
                        .collect(),
                ),
            );
            if let Some(exif_val) = exif {
                map.insert("exif".into(), exif_val);
            }
            if let Some(ocr_row) = ocr
                && ocr_row.has_text
                && !ocr_row.ocr_text.trim().is_empty()
            {
                map.insert("ocrText".into(), json!(ocr_row.ocr_text));
                if !ocr_row.engine.is_empty() {
                    map.insert("ocrEngine".into(), json!(ocr_row.engine));
                }
            }
        }
        Ok(item)
    })
    .await
}

/// Most items one `POST /api/item/infos` call may request.
pub const MAX_BATCH_INFO_ITEMS: usize = 64;

/// Maximum JSON request body accepted by `POST /api/item/infos`.
pub const MAX_BATCH_INFO_BODY_BYTES: usize = 16 * 1024;

/// `POST /api/item/infos` `{ "ids": [...] }` — fetches item metadata for up to
/// [`MAX_BATCH_INFO_ITEMS`] items in a single round-trip.
///
/// Deduplicates requested IDs (including Eagle + numeric aliases for the same item) while
/// preserving first-seen request order. Missing items and items inside folders currently locked
/// for the caller's session are silently omitted so locked items remain indistinguishable from
/// absent IDs.
pub async fn item_infos(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || item_infos_impl(&state, &body)).await
}

fn item_infos_impl(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let raw_ids = match body.get("ids") {
        Some(Value::Array(ids)) => ids,
        _ => return Err(ApiError::bad_request("ids must be an array of item ids")),
    };
    if raw_ids.len() > MAX_BATCH_INFO_ITEMS {
        return Err(ApiError::bad_request(format!(
            "at most {MAX_BATCH_INFO_ITEMS} ids per request"
        )));
    }
    if raw_ids.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let mut raws = Vec::with_capacity(raw_ids.len());
    let mut seen_raw = HashSet::with_capacity(raw_ids.len());
    for entry in raw_ids {
        let raw = item_id_from_json(&json!({ "id": entry }))
            .ok_or_else(|| ApiError::bad_request("ids must hold item ids"))?;
        if seen_raw.insert(raw.clone()) {
            raws.push(raw);
        }
    }
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    let resolved_ids = resolve_item_ids(&db, &raws)?;
    if resolved_ids.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let item_ids: Vec<ItemId> = resolved_ids.iter().copied().map(ItemId).collect();
    let locked_items = state
        .locked_item_ids_among(&db, current_session_id(), &item_ids)
        .map_err(storage)?;
    let visible_ids: Vec<u32> = resolved_ids
        .into_iter()
        .filter(|id| !locked_items.contains(&ItemId(*id)))
        .collect();
    if visible_ids.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let records = load_records(&db, &visible_ids)?;
    Ok(Value::Array(records.iter().map(item_json).collect()))
}

// ---------------------------------------------------------------------------------------------
// Sync delta
// ---------------------------------------------------------------------------------------------

/// `GET /api/sync/delta?since=<ms>&limit=<n>&afterId=<u32>[&checkTombstones=1]`
///
/// With `checkTombstones=1`, a cursor older than `schema_meta['tombstones_since_ms']` gets
/// `410 Gone`: deletions after it may have been pruned, so the client must sync again from the
/// start and drop what it no longer receives. A client sends it on incremental syncs only; the
/// cursor of a full sync's later pages is an item time and may legitimately be older.
pub async fn sync_delta(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    run_json(move || sync_delta_impl(&state, &params)).await
}

fn sync_delta_impl(
    state: &DaemonState,
    params: &HashMap<String, String>,
) -> Result<Value, ApiError> {
    let since = match params.get("since").map(|value| value.trim()) {
        None | Some("") => None,
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| ApiError::bad_request("since must be an integer (ms)"))?,
        ),
    };
    let after_id = match params.get("afterId").map(|value| value.trim()) {
        None | Some("") => 0,
        Some(raw) => raw
            .parse::<u32>()
            .map_err(|_| ApiError::bad_request("afterId must be an unsigned integer"))?,
    };
    let limit = params
        .get("limit")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DELTA_DEFAULT_LIMIT)
        .clamp(1, DELTA_MAX_LIMIT);

    let check_tombstones = params
        .get("checkTombstones")
        .is_some_and(|value| matches!(value.trim(), "1" | "true"));
    let full_sync = params
        .get("fullSync")
        .is_some_and(|value| matches!(value.trim(), "1" | "true"));

    let db = read_db(state)?;
    // Delta sync populates mobile's unencrypted local SQLite catalog, so it must ALWAYS exclude
    // every password-protected folder (`session_id = None`), even if the folder is temporarily
    // unlocked for live HTTP browsing. Read the lock snapshot before opening `snapshot(&db)` so
    // `db` is in autocommit and hits the shared lock cache.
    let lock_snap = state.folder_lock_snapshot(&db).map_err(storage)?;
    let all_protected = &lock_snap.all_protected_ids;
    let lock_generation = lock_snap.lock_generation.clone();
    let view = snapshot(&db)?;
    // Tombstones older than this floor may be gone (pruned, or older than the tombstone table).
    let tombstones_since: i64 = db
        .conn()
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM schema_meta WHERE key = ?1",
            [phoenix_db::maintenance::TOMBSTONES_SINCE_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_err("read tombstone floor"))?
        .unwrap_or(0);
    if check_tombstones
        && let Some(since) = since
        && since < tombstones_since
    {
        return Err(ApiError::new(
            StatusCode::GONE,
            format!(
                "deletions before {tombstones_since} are no longer recorded; sync again from the start"
            ),
        ));
    }
    let mut deleted_ids: Vec<String> = Vec::new();
    let (records, has_more, mut next_since_after) = {
        let mut sql = String::from("SELECT i.id FROM items i WHERE 1 = 1");
        let mut args: Vec<SqlValue> = Vec::new();
        if let Some(since_ms) = since {
            sql.push_str(" AND (i.modified_at_ms, i.id) > (?1, ?2)");
            args.push(SqlValue::Integer(since_ms));
            args.push(SqlValue::Integer(i64::from(after_id)));
        }
        append_excluded_folders_clause(&mut sql, &mut args, "i.id", all_protected);
        sql.push_str(&format!(
            " ORDER BY i.modified_at_ms ASC, i.id ASC LIMIT ?{}",
            args.len() + 1
        ));
        args.push(SqlValue::Integer(limit as i64 + 1));
        let mut statement = db.conn().prepare(&sql).map_err(sql_err("prepare delta"))?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(args), |row| row.get::<_, i64>(0))
            .map_err(sql_err("query delta"))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(sql_err("read delta row"))? as u32);
        }
        drop(statement);
        let has_more = ids.len() > limit;
        ids.truncate(limit);
        let records = load_records(&db, &ids)?;
        let next_since_after = match records.last() {
            Some(last) => (last.modified, last.numeric_id),
            None => (since.unwrap_or(0), after_id),
        };
        (records, has_more, next_since_after)
    };
    // Reconcile the vault eviction tracker against the read snapshot so ONLY genuine
    // public→protected transitions are emitted in `deletedIds` (never pre-existing vault items,
    // never brand-new items created directly inside a locked folder, never unflagged page 2 or
    // `?since=1` probes).
    let incremental_since = since.filter(|&s| s > 0 && !full_sync);
    let eviction_page_end = if has_more {
        Some(next_since_after.0)
    } else {
        None
    };
    let (eviction_floor_ms, raw_evictions) = state
        .reconcile_and_list_vault_evictions(
            &db,
            all_protected,
            incremental_since,
            eviction_page_end,
        )
        .map_err(storage)?;
    state.note_observed_public_items(records.iter().map(|r| r.numeric_id));
    if check_tombstones
        && let Some(since_ms) = incremental_since
        && !all_protected.is_empty()
        && since_ms < eviction_floor_ms
    {
        return Err(ApiError::new(
            StatusCode::GONE,
            format!(
                "protected folder changes before {eviction_floor_ms} predate this daemon's \
                 eviction history; sync again from the start"
            ),
        ));
    }
    if !raw_evictions.is_empty() && !all_protected.is_empty() {
        // Keep only evictions whose item is STILL currently in a protected folder (an item moved
        // back out to public will arrive in `items` instead).
        let unique_eids: Vec<&str> = {
            let mut seen = HashSet::with_capacity(raw_evictions.len());
            raw_evictions
                .iter()
                .filter_map(|(_, eid)| seen.insert(eid.as_str()).then_some(eid.as_str()))
                .collect()
        };
        let eids_json = serde_json::to_string(&unique_eids)
            .map_err(|e| ApiError::internal(format!("encode evicted ids: {e}")))?;
        let mut still_sql = String::from(
            "SELECT i.eagle_id FROM items i
             WHERE i.eagle_id IN (SELECT value FROM json_each(?1)) AND ",
        );
        let mut still_args = vec![SqlValue::Text(eids_json)];
        append_folder_membership_exists(&mut still_sql, &mut still_args, "i.id", all_protected);
        let mut stmt = db
            .conn()
            .prepare(&still_sql)
            .map_err(sql_err("verify evicted items"))?;
        let still_protected: HashSet<String> = stmt
            .query_map(rusqlite::params_from_iter(still_args), |r| {
                r.get::<_, String>(0)
            })
            .map_err(sql_err("query evicted items"))?
            .collect::<rusqlite::Result<HashSet<_>>>()
            .map_err(sql_err("read evicted item"))?;
        drop(stmt);
        let mut emitted = HashSet::new();
        let mut newest_evict: Option<i64> = None;
        for (at, eid) in raw_evictions {
            if still_protected.contains(&eid) && emitted.insert(eid.clone()) {
                deleted_ids.push(eid);
                newest_evict = Some(newest_evict.map_or(at, |n| n.max(at)));
            }
        }
        if !has_more
            && let Some(newest) = newest_evict
            && newest > next_since_after.0
        {
            next_since_after = (newest, 0);
        }
    }
    // Hard deletions (Empty Trash) leave no row to page over: they come from the tombstone
    // table. A first/full sync (`since.is_none() || full_sync`) has nothing to remove.
    // Multi-page incremental syncs emit tombstones in `(since, page_end]` on every intermediate
    // page and `(since, ∞)` on the final page, so advancing `nextSince` across pages never skips
    // deletions that landed between pages and never repeats them.
    if let Some(since) = since
        && !full_sync
    {
        let mut seen_deleted: HashSet<String> = deleted_ids.iter().cloned().collect();
        if has_more {
            let page_end = next_since_after.0;
            if page_end > since {
                let mut statement = db
                    .conn()
                    .prepare(
                        "SELECT d.eagle_id FROM deleted_items d
                         WHERE d.deleted_at_ms > ?1 AND d.deleted_at_ms <= ?2
                           AND NOT EXISTS (SELECT 1 FROM items i WHERE i.eagle_id = d.eagle_id)
                         ORDER BY d.deleted_at_ms ASC, d.eagle_id ASC",
                    )
                    .map_err(sql_err("prepare tombstones"))?;
                let rows = statement
                    .query_map([since, page_end], |row| row.get::<_, String>(0))
                    .map_err(sql_err("query tombstones"))?;
                for row in rows {
                    let eagle_id = row.map_err(sql_err("read tombstone"))?;
                    if seen_deleted.insert(eagle_id.clone()) {
                        deleted_ids.push(eagle_id);
                    }
                }
            }
        } else {
            let mut statement = db
                .conn()
                .prepare(
                    "SELECT d.eagle_id, d.deleted_at_ms FROM deleted_items d
                     WHERE d.deleted_at_ms > ?1
                       AND NOT EXISTS (SELECT 1 FROM items i WHERE i.eagle_id = d.eagle_id)
                     ORDER BY d.deleted_at_ms ASC, d.eagle_id ASC",
                )
                .map_err(sql_err("prepare tombstones"))?;
            let rows = statement
                .query_map([since], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(sql_err("query tombstones"))?;
            let mut newest = None;
            for row in rows {
                let (eagle_id, at) = row.map_err(sql_err("read tombstone"))?;
                if seen_deleted.insert(eagle_id.clone()) {
                    deleted_ids.push(eagle_id);
                }
                newest = Some(newest.map_or(at, |n: i64| n.max(at)));
            }
            // Move the cursor past what was just reported, so an idle library does not
            // resend the same tombstones forever (the id half restarts at 0).
            if let Some(newest) = newest
                && newest > next_since_after.0
            {
                next_since_after = (newest, 0);
            }
        }
    }
    // A finished sync never hands out a cursor below the tombstone or vault-eviction floor, or its
    // next incremental sync with `checkTombstones=1` would get 410 again although nothing was missed.
    let effective_floor = tombstones_since.max(eviction_floor_ms);
    if !has_more && next_since_after.0 < effective_floor {
        next_since_after = (effective_floor, 0);
    }
    drop(view);
    drop(db);

    let (next_since, next_after) = next_since_after;
    Ok(json!({
        "items": records.iter().map(delta_json).collect::<Vec<_>>(),
        "deletedIds": deleted_ids,
        "serverEpoch": state.current_epoch(),
        "lockGeneration": lock_generation,
        "protectedFolderIds": lock_snap.all_protected_external_ids,
        "nextSince": next_since,
        "nextAfterId": next_after,
        "hasMore": has_more,
    }))
}

// ---------------------------------------------------------------------------------------------
// Update
// ---------------------------------------------------------------------------------------------

/// Resolves and creates the requested tag names, returning user-provenance assignments.
pub fn replace_tags(
    db: &PhoenixDb,
    tag_names: &[String],
    source: &str,
) -> Result<Vec<TagAssignment>, ApiError> {
    let timestamp = now_ms();
    let mut unique_names = Vec::with_capacity(tag_names.len());
    let mut seen = HashSet::new();
    for name in tag_names {
        let name = name.trim();
        if !name.is_empty() && seen.insert(name.to_string()) {
            unique_names.push(name);
        }
    }
    if unique_names.is_empty() {
        return Ok(Vec::new());
    }
    let mut assignments = Vec::with_capacity(unique_names.len());
    let needs_tx = db.conn().is_autocommit() && unique_names.len() > 1;
    let tx = if needs_tx {
        Some(
            db.conn()
                .unchecked_transaction()
                .map_err(sql_err("begin replace_tags transaction"))?,
        )
    } else {
        None
    };
    {
        let conn: &rusqlite::Connection = tx.as_deref().unwrap_or_else(|| db.conn());
        let mut insert_stmt = conn
            .prepare_cached("INSERT OR IGNORE INTO tags (name, group_id) VALUES (?1, NULL)")
            .map_err(sql_err("prepare insert tag"))?;
        let mut select_stmt = conn
            .prepare_cached("SELECT id FROM tags WHERE name = ?1")
            .map_err(sql_err("prepare read tag id"))?;
        for name in unique_names {
            // Existing tags keep their `group_id`.
            insert_stmt.execute([name]).map_err(sql_err("insert tag"))?;
            let tag_id: u32 = select_stmt
                .query_row([name], |row| row.get(0))
                .map_err(sql_err("read tag id"))?;
            assignments.push(TagAssignment {
                tag_id: TagId(tag_id),
                suggested: false,
                provenance: Provenance {
                    source: source.to_string(),
                    updated_at_ms: timestamp,
                    confidence_bps: None,
                },
            });
        }
    }
    if let Some(tx) = tx {
        tx.commit()
            .map_err(sql_err("commit replace_tags transaction"))?;
    }
    Ok(assignments)
}

fn optional_text_field(body: &Value, key: &str) -> Result<Option<Option<String>>, ApiError> {
    match body.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(value)) => Ok(Some(Some(value.clone()))),
        Some(_) => Err(ApiError::bad_request(format!(
            "{key} must be a string or null"
        ))),
    }
}

fn optional_bool_field(body: &Value, key: &str) -> Result<Option<bool>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a boolean"))),
    }
}

fn string_list_field(body: &Value, key: &str) -> Result<Option<Vec<String>>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| ApiError::bad_request(format!("{key} must be strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(ApiError::bad_request(format!(
            "{key} must be an array of strings"
        ))),
    }
}

/// Extracts an item id that may be serialized as a JSON string or number.
pub fn item_id_from_json(body: &Value) -> Option<String> {
    match body.get("id") {
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => None,
    }
}

/// Refuses a write with `423 Locked` while Suzaku Desktop's Read-Only Mode is on. Every route
/// that changes the library calls it, for a paired phone as well as for local tools:
/// `read_only_mode: true` in the same
/// `desktop_settings.json` the MCP policy is read from. Read on every call, so toggling it in
/// the desktop takes effect at once. No settings file (a headless daemon), an unreadable one or
/// a missing field mean writable: only an explicit `true` locks.
pub(crate) fn require_writable(state: &DaemonState) -> Result<(), ApiError> {
    if read_only_mode(state) {
        Err(ApiError::new(
            StatusCode::LOCKED,
            "Read-Only Mode is on in Suzaku Desktop; turn it off to change the library",
        ))
    } else {
        Ok(())
    }
}

/// Whether Suzaku Desktop's Read-Only Mode is on right now (see [`require_writable`]).
///
/// Fails closed (`true`) when `desktop_settings.json` exists on disk but cannot be read or parsed,
/// or carries a non-boolean `read_only_mode` field. A missing settings file (headless daemon or
/// desktop not yet run) or a missing `read_only_mode` key defaults to writable (`false`).
pub(crate) fn read_only_mode(state: &DaemonState) -> bool {
    let Some(path) = state.mcp_settings.as_deref() else {
        return false;
    };
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let Ok(Value::Object(settings)) =
        serde_json::from_str::<Value>(raw.strip_prefix('\u{feff}').unwrap_or(&raw))
    else {
        return true;
    };
    match settings.get("read_only_mode") {
        None => false,
        Some(Value::Bool(enabled)) => *enabled,
        Some(_) => true,
    }
}

/// Suzaku Desktop's `desktop_settings.json` (the file the MCP policy is read from), read now;
/// `None` without one (a headless daemon) or when it does not parse.
fn desktop_settings(state: &DaemonState) -> Option<Value> {
    let raw = std::fs::read_to_string(state.mcp_settings.as_deref()?.as_path()).ok()?;
    serde_json::from_str(raw.strip_prefix('\u{feff}').unwrap_or(&raw)).ok()
}

/// `GET /api/library/history` (Eagle): the library paths Suzaku Desktop opened recently,
/// newest first, from its settings; `[]` without them. Local paths, so only for the trusted
/// local caller (a paired phone gets `403`). This daemon serves one library: switching is
/// the desktop's job.
pub async fn library_history(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
) -> Response {
    run_json(move || {
        if !caller.trusted {
            return Err(ApiError::forbidden(
                "Only the local daemon token may read the library history",
            ));
        }
        let paths: Vec<String> = desktop_settings(&state)
            .and_then(|settings| settings.get("recent_libraries").cloned())
            .and_then(|list| serde_json::from_value(list).ok())
            .unwrap_or_default();
        Ok(json!(paths))
    })
    .await
}

/// Persists a write made outside the ChangeSet machinery: bumps the epoch and invalidates the
/// in-memory index (while the writer is still held, so a concurrent hydration retries). The
/// index is rebuilt lazily by the next RPC/MCP request that needs it, never here, so one edit
/// does not scan the whole library.
pub fn finish_write(state: &DaemonState, db: MutexGuard<'_, PhoenixDb>) -> Result<(), ApiError> {
    state.invalidate_index(&db);
    drop(db);
    Ok(())
}

#[path = "matching.rs"]
mod matching;
#[cfg(test)]
pub(crate) use matching::edit as edit_matching;
pub use matching::{
    changeset_history, changeset_status, recover_interrupted, undo_matching, update_matching,
};

/// Dedicated route so a legacy daemon cannot silently acknowledge an unknown update field.
pub async fn image_edit(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || {
        require_writable(&state)?;
        let raw = item_id_from_json(&body).ok_or_else(|| ApiError::bad_request("Missing id"))?;
        let edit: phoenix_core::ItemEdit = serde_json::from_value(body["imageEdit"].clone())
            .map_err(|_| ApiError::bad_request("Invalid image edit"))?;
        if edit.turns > 3 || edit.crop.is_some_and(|r| r.clamped() != r) {
            return Err(ApiError::bad_request("Invalid orientation or crop"));
        }
        let copy = optional_bool_field(&body, "copy")?.unwrap_or(false);
        let options = crate::image_copy::CopyOptions {
            format: match body.get("format") {
                None | Some(Value::Null) => None,
                Some(Value::String(format)) => Some(crate::image_copy::CopyFormat::parse(format)?),
                Some(_) => return Err(ApiError::bad_request("format must be a string")),
            },
            remove_location: optional_bool_field(&body, "removeLocation")?.unwrap_or(false),
        };
        if !copy && options != crate::image_copy::CopyOptions::default() {
            return Err(ApiError::bad_request(
                "format and removeLocation apply to copies only (copy: true)",
            ));
        }
        let mut db = lock_db_writable(&state)?;
        let item =
            resolve_item(&db, &raw)?.ok_or_else(|| ApiError::not_found("Image not found"))?;
        ensure_item_unlocked(&state, &db, current_session_id(), item.id)?;
        if item.kind != MediaKind::Image
            || (!matches!(
                item.ext.as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "heic" | "heif" | "avif"
            ) && !phoenix_media::raw::is_raw_ext(&item.ext))
        {
            return Err(ApiError::bad_request(
                "Choose a still JPEG, PNG, HEIC, AVIF, WebP or Camera RAW",
            ));
        }
        if copy {
            drop(db);
            return edited_copy(&state, &raw, &item, edit, options);
        }
        if item.ext == "webp" && edit != phoenix_core::ItemEdit::default() {
            drop(db);
            crate::image_copy::still_webp(&crate::original::source_path(&state, &raw)?)?;
            db = lock_db_writable(&state)?;
            if resolve_item_id(&db, &raw)? != Some(item.id.0) {
                return Err(ApiError::not_found("Image changed"));
            }
        }
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sql_err("begin image edit"))?;
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms()).map_err(storage)?;
        phoenix_db::edits::set_item_edit(&tx, item.id, edit, stamp).map_err(storage)?;
        tx.execute(
            "UPDATE items SET modified_at_ms=max(modified_at_ms+1,?1) WHERE id=?2",
            rusqlite::params![stamp, item.id.0],
        )
        .map_err(sql_err("stamp image edit"))?;
        tx.commit().map_err(sql_err("commit image edit"))?;
        let result = item_json_by_id(&db, item.id.0)?;
        finish_write(&state, db)?;
        Ok(result)
    })
    .await
}

fn edited_copy(
    state: &DaemonState,
    raw: &str,
    item: &Item,
    edit: phoenix_core::ItemEdit,
    options: crate::image_copy::CopyOptions,
) -> Result<Value, ApiError> {
    let _slot = state
        .image_render
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Another copy is rendering"))?;
    let path = crate::original::source_path(state, raw)?;
    let (ext, bytes) = crate::image_copy::render(&path, &item.ext, edit, options)?;
    persist_upload(
        state,
        &json!({"filename":format!("{}-edited.{ext}",item.name)}),
        &bytes,
        None,
        CaptureMeta {
            inherit_folders_from: Some(item.id),
            ..CaptureMeta::default()
        },
    )
}

/// `POST /api/item/update` — writes into Phoenix's own SQLite store only.
pub async fn item_update(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || item_update_impl(&state, caller, &body)).await
}

/// Who is calling, as decided by the router's guard: `trusted` is only the local process that
/// holds the per-run `rpc.token` (the desktop, the CLI, the tagger), never a paired phone or
/// browser extension.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caller {
    pub trusted: bool,
    pub session_id: u64,
    pub is_browser_extension: bool,
}

impl Caller {
    pub(crate) fn require_trusted(self, forbidden_message: &'static str) -> Result<(), ApiError> {
        if self.trusted {
            Ok(())
        } else {
            Err(ApiError::forbidden(forbidden_message))
        }
    }
}

/// Runs a blocking trusted JSON route on the blocking pool.
pub(crate) async fn handle_trusted_route(
    state: DaemonState,
    caller: Caller,
    forbidden_message: &'static str,
    route: &'static str,
    body: Value,
    dispatch: fn(&DaemonState, &str, &Value) -> Result<Value, ApiError>,
) -> Response {
    run_json(move || {
        caller.require_trusted(forbidden_message)?;
        dispatch(&state, route, &body)
    })
    .await
}

/// Extracts the first string value found under `keys` without trimming; `None` when absent/null.
pub(crate) fn json_string_raw(body: &Value, keys: &[&str]) -> Result<Option<String>, ApiError> {
    for key in keys {
        match body.get(*key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(value)) => return Ok(Some(value.clone())),
            Some(_) => return Err(ApiError::bad_request(format!("{key} must be a string"))),
        }
    }
    Ok(None)
}

/// Extracts the first trimmed non-empty string (or coerced number when `allow_number` is true)
/// found under `keys`; `None` when absent/null.
pub(crate) fn json_string_non_empty(
    body: &Value,
    keys: &[&str],
    allow_number: bool,
) -> Result<Option<String>, ApiError> {
    for key in keys {
        match body.get(*key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(raw)) if !raw.trim().is_empty() => {
                return Ok(Some(raw.trim().to_string()));
            }
            Some(Value::Number(raw)) if allow_number => return Ok(Some(raw.to_string())),
            Some(_) => {
                return Err(ApiError::bad_request(format!(
                    "{key} must be a non-empty string"
                )));
            }
        }
    }
    Ok(None)
}

/// Resolves an Eagle named colour token (`red`, `aqua`, …) or `#RRGGBB` into stored lowercase hex.
pub(crate) fn parse_eagle_color_hex(
    raw: &str,
    allow_none_in_hint: bool,
) -> Result<String, ApiError> {
    phoenix_eagle::sync_back::eagle_color_hex(&raw.to_ascii_lowercase())
        .map(str::to_string)
        .or_else(|| phoenix_db::manage::normalize_hex(raw))
        .ok_or_else(|| {
            ApiError::bad_request(if allow_none_in_hint {
                "color must be red, orange, yellow, green, aqua, blue, purple, pink, none or #RRGGBB"
            } else {
                "color must be red, orange, yellow, green, aqua, blue, purple, pink or #RRGGBB"
            })
        })
}

/// One tag to add: its name and, for a trusted caller, the model confidence to store with it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TagEntry {
    pub name: String,
    pub confidence_bps: Option<u16>,
}

/// Provenance a trusted caller stamps on the tags it adds.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TagSource {
    pub source: String,
    pub confidence_bps: Option<u16>,
}

/// Sources a caller may not claim: they mean a human, the phone, or an import.
const RESERVED_SOURCES: [&str; 4] = ["user", "mobile", "eagle-import", "eagle-api"];

/// A confidence in `0.0..=1.0` as the basis points the database stores.
pub(crate) fn confidence_to_bps(value: &Value, what: &str) -> Result<u16, ApiError> {
    let number = value
        .as_f64()
        .filter(|number| number.is_finite() && (0.0..=1.0).contains(number))
        .ok_or_else(|| ApiError::bad_request(format!("{what} must be a number from 0 to 1")))?;
    Ok((number * 10_000.0).round() as u16)
}

/// `source` (and an optional default `confidence`) of a request; `None` when the caller sent
/// neither. Only a trusted caller may send them.
pub(crate) fn parse_tag_source(
    body: &Value,
    caller: Caller,
) -> Result<Option<TagSource>, ApiError> {
    let source = body.get("source").filter(|value| !value.is_null());
    let confidence = body.get("confidence").filter(|value| !value.is_null());
    if source.is_none() && confidence.is_none() {
        return Ok(None);
    }
    if !caller.trusted {
        return Err(ApiError::forbidden(
            "Only the local daemon token may set tag provenance",
        ));
    }
    let source = source
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .ok_or_else(|| ApiError::bad_request("confidence needs a source string"))?;
    if source.chars().count() > 64 || source.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "source is at most 64 printable characters",
        ));
    }
    if RESERVED_SOURCES.contains(&source.to_ascii_lowercase().as_str()) {
        return Err(ApiError::bad_request(format!(
            "source {source} is reserved; use a name like ai:wd3-v1"
        )));
    }
    let confidence_bps = confidence
        .map(|value| confidence_to_bps(value, "confidence"))
        .transpose()?;
    Ok(Some(TagSource {
        source: source.to_string(),
        confidence_bps,
    }))
}

/// `addTags`: names, or `{name, confidence}` objects (the latter only from a trusted caller).
pub(crate) fn parse_tag_entries(
    body: &Value,
    key: &str,
    caller: Caller,
) -> Result<Option<Vec<TagEntry>>, ApiError> {
    let list = match body.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(list)) => list,
        Some(_) => return Err(ApiError::bad_request(format!("{key} must be an array"))),
    };
    let mut entries = Vec::with_capacity(list.len());
    for entry in list {
        match entry {
            Value::String(name) => entries.push(TagEntry {
                name: name.clone(),
                confidence_bps: None,
            }),
            Value::Object(map) => {
                if !caller.trusted {
                    return Err(ApiError::forbidden(
                        "Only the local daemon token may set tag provenance",
                    ));
                }
                let name = map
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ApiError::bad_request(format!("{key}: entries need a name")))?;
                let confidence_bps = map
                    .get("confidence")
                    .filter(|value| !value.is_null())
                    .map(|value| confidence_to_bps(value, "confidence"))
                    .transpose()?;
                entries.push(TagEntry {
                    name: name.to_string(),
                    confidence_bps,
                });
            }
            _ => {
                return Err(ApiError::bad_request(format!(
                    "{key} must hold names or {{name, confidence}} objects"
                )));
            }
        }
    }
    Ok(Some(entries))
}

/// The fields of a `POST /api/item/update` body, parsed once (a batch applies them to each id).
struct ItemUpdateRequest {
    tags: Option<Vec<String>>,
    folders: Option<Vec<String>>,
    annotation: Option<Option<String>>,
    url: Option<Option<String>>,
    favourite: Option<bool>,
    seen: Option<bool>,
    trash: Option<bool>,
    name: Option<String>,
    star: Option<u64>,
    tag_source: Option<TagSource>,
    tag_delta: Option<TagDelta>,
    folder_delta: Option<ListDelta>,
}

impl ItemUpdateRequest {
    fn parse(body: &Value, caller: Caller) -> Result<Self, ApiError> {
        let name = match body.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.trim().is_empty() => {
                Some(value.trim().to_string())
            }
            Some(_) => return Err(ApiError::bad_request("name must be a non-empty string")),
        };
        let star = match body.get("star") {
            None => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or_else(|| ApiError::bad_request("star must be an integer"))?,
            ),
        };
        Ok(Self {
            tags: string_list_field(body, "tags")?,
            folders: string_list_field(body, "folders")?,
            annotation: optional_text_field(body, "annotation")?,
            url: optional_text_field(body, "url")?,
            favourite: optional_bool_field(body, "favourite")?,
            seen: optional_bool_field(body, "seen")?,
            trash: optional_bool_field(body, "trash")?,
            name,
            star,
            tag_source: parse_tag_source(body, caller)?,
            tag_delta: tag_list_delta(body, caller)?,
            folder_delta: list_delta(body, "addFolders", "removeFolders", "folders")?,
        })
    }

    fn touches_other_fields(&self) -> bool {
        self.tags.is_some()
            || self.folders.is_some()
            || self.annotation.is_some()
            || self.url.is_some()
            || self.favourite.is_some()
            || self.seen.is_some()
            || self.trash.is_some()
            || self.name.is_some()
            || self.star.is_some()
    }
}

/// One item after [`apply_item_update`]: `written` is false for a no-op (an already applied
/// list delta), and `previous_tags` is set when only metadata changed (the cheap index patch).
/// `row_changes` counts the rows the item write itself changed (not tags it created).
struct AppliedItemUpdate {
    item: Item,
    written: bool,
    row_changes: u64,
    previous_tags: Option<Vec<TagAssignment>>,
    previous_folders: Vec<FolderId>,
    tags_added: Option<Vec<String>>,
}

/// Starts the write transaction of an item update, mapping a busy library to 503.
pub(crate) fn begin_item_update(db: &PhoenixDb) -> Result<rusqlite::Transaction<'_>, ApiError> {
    rusqlite::Transaction::new_unchecked(db.conn(), rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| match error {
            rusqlite::Error::SqliteFailure(failure, _)
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The library is busy. Try again.",
                )
            }
            other => ApiError::internal(format!("begin item update: {other}")),
        })
}

/// Applies `request` to item `raw` inside the caller's open write transaction. The read and
/// the write share that transaction, so a list delta is applied to the record as it is now.
fn apply_item_update(
    db: &PhoenixDb,
    tx: &rusqlite::Transaction<'_>,
    locked_folders: &HashSet<FolderId>,
    raw: &str,
    request: &ItemUpdateRequest,
    timestamp: i64,
) -> Result<AppliedItemUpdate, ApiError> {
    let mut item = resolve_item(db, raw)?
        .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
    if !locked_folders.is_empty() && item.folders.iter().any(|fid| locked_folders.contains(fid)) {
        return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
    }
    let lists_before = (item.tags.clone(), item.folders.clone());
    let mut tags_added: Option<Vec<String>> = None;

    if let Some(tag_names) = &request.tags {
        item.tags = replace_tags(db, tag_names, "eagle-api")?;
    }
    if let Some((add, remove)) = &request.tag_delta {
        tags_added = Some(apply_tag_delta(
            db,
            &mut item,
            add,
            remove,
            request.tag_source.as_ref(),
        )?);
    }
    if let Some(folder_raws) = &request.folders {
        let mut resolved = Vec::with_capacity(folder_raws.len());
        for folder in folder_raws {
            let id = resolve_folder_id(db, folder)?
                .ok_or_else(|| ApiError::not_found(format!("folder {folder} not found")))?;
            if !resolved.contains(&FolderId(id)) {
                resolved.push(FolderId(id));
            }
        }
        item.folders = resolved;
    }
    if let Some((add, remove)) = &request.folder_delta {
        apply_folder_delta(db, &mut item, add, remove)?;
    }
    if !locked_folders.is_empty() && item.folders.iter().any(|fid| locked_folders.contains(fid)) {
        return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
    }
    if let Some(annotation) = &request.annotation {
        item.annotation = annotation.clone();
    }
    if let Some(url) = &request.url {
        item.url = url.clone();
    }
    if let Some(star) = request.star {
        item.rating = clamp_rating(u8::try_from(star).unwrap_or(u8::MAX));
    }
    if let Some(favourite) = request.favourite {
        item.favourite = favourite;
    }
    if let Some(seen) = request.seen {
        item.seen = seen;
    }
    if let Some(name) = &request.name {
        item.name = name.clone();
    }
    // A list delta that is already applied (a retried request) changes nothing: no write, and
    // the item keeps its modification time.
    let same_folders = item.folders == lists_before.1;
    if !request.touches_other_fields() && same_folders && item.tags == lists_before.0 {
        return Ok(AppliedItemUpdate {
            item,
            written: false,
            row_changes: 0,
            previous_tags: None,
            previous_folders: lists_before.1,
            tags_added,
        });
    }
    if let Some(trash) = request.trash {
        item.trashed_at_ms = trash.then_some(timestamp);
    }
    item.modified_at_ms = timestamp;
    let before = db.conn().total_changes();
    let previous_tags = same_folders.then_some(lists_before.0);
    if let Some(previous_tags) = &previous_tags {
        phoenix_db::items::update_metadata_in_tx(tx, &item, previous_tags).map_err(storage)?;
    } else {
        phoenix_db::items::upsert_item_in_tx(tx, &item).map_err(storage)?;
    }
    Ok(AppliedItemUpdate {
        row_changes: db.conn().total_changes() - before,
        item,
        written: true,
        previous_tags,
        previous_folders: lists_before.1,
        tags_added,
    })
}

fn item_update_impl(state: &DaemonState, caller: Caller, body: &Value) -> Result<Value, ApiError> {
    require_writable(state)?;
    let raw = item_id_from_json(body).ok_or_else(|| ApiError::bad_request("missing item id"))?;
    let request = ItemUpdateRequest::parse(body, caller)?;
    let db = lock_db_writable(state)?;
    let lock_snap = state.folder_lock_snapshot(&db).map_err(storage)?;
    let locked_folders = state
        .locked_folder_set_for(&db, current_session_id())
        .map_err(storage)?;
    let tx = begin_item_update(&db)?;
    let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms()).map_err(storage)?;
    let applied = apply_item_update(&db, &tx, &locked_folders, &raw, &request, stamp)?;
    let numeric = applied.item.id.0;
    if !applied.written {
        drop(tx);
        let mut json = item_json_by_id(&db, numeric)?;
        json["updated"] = Value::Bool(false);
        if let Some(added) = applied.tags_added {
            json["tagsAdded"] = json!(added);
        }
        return Ok(json);
    }
    tx.commit().map_err(sql_err("commit item update"))?;
    if !lock_snap.all_protected_ids.is_empty() {
        let protected: HashSet<FolderId> = lock_snap.all_protected_ids.iter().copied().collect();
        let was_protected = applied
            .previous_folders
            .iter()
            .any(|fid| protected.contains(fid));
        let now_protected = applied
            .item
            .folders
            .iter()
            .any(|fid| protected.contains(fid));
        if !was_protected && now_protected {
            state.record_vault_evictions(std::iter::once((
                applied.item.id.0,
                applied.item.modified_at_ms,
                applied.item.eagle_id.0.clone(),
            )));
        }
    }
    if request.trash.is_none() {
        // The single-item metadata route preserves dimensions, active status and swatches.
        // Do not make a viewer's mark-seen invalidate the similarity index.
        state.similarity_cache.metadata_write(applied.row_changes);
    }
    // Publish even if serializing the reply fails after COMMIT.
    let changes_before = db
        .conn()
        .total_changes()
        .saturating_sub(applied.row_changes);
    state.index_item_rewritten(
        &db,
        &applied.item,
        applied.previous_tags.as_deref(),
        Some(changes_before),
    );
    let mut json = item_json_by_id(&db, numeric)?;
    drop(db);
    json["updated"] = Value::Bool(true);
    if let Some(added) = applied.tags_added {
        json["tagsAdded"] = json!(added);
    }
    Ok(json)
}

/// Most items one `POST /api/item/batch-update` call may carry.
pub const MAX_BATCH_UPDATE_ITEMS: usize = 256;

/// `POST /api/item/batch-update` — one uniform edit (`update`, the fields of
/// `POST /api/item/update`) for up to [`MAX_BATCH_UPDATE_ITEMS`] `ids`, in one write
/// transaction. Each item runs in its own savepoint: one that fails (missing, a folder that is
/// gone) is rolled back alone and reported with its status, the rest commit together. The
/// reply is compact, `{results:[{id, updated, modifiedAt}|{id, status, error}]}`, in request
/// order; a client re-reads changed items through the delta sync.
pub async fn item_batch_update(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || item_batch_update_impl(&state, caller, &body)).await
}

enum BatchFolderEdit {
    None,
    Replace(Vec<FolderId>),
    Delta {
        add: Vec<FolderId>,
        remove: HashSet<FolderId>,
    },
}

fn pre_resolve_batch_folders(
    db: &PhoenixDb,
    request: &ItemUpdateRequest,
) -> Result<Result<BatchFolderEdit, (StatusCode, String)>, ApiError> {
    if let Some(folder_raws) = &request.folders {
        let mut resolved = Vec::with_capacity(folder_raws.len());
        for folder in folder_raws {
            match resolve_folder_id(db, folder) {
                Ok(Some(id)) => {
                    if !resolved.contains(&FolderId(id)) {
                        resolved.push(FolderId(id));
                    }
                }
                Ok(None) => {
                    return Ok(Err((
                        StatusCode::NOT_FOUND,
                        format!("folder {folder} not found"),
                    )));
                }
                Err(err) if err.status.is_server_error() => return Err(err),
                Err(err) => return Ok(Err((err.status, err.message))),
            }
        }
        return Ok(Ok(BatchFolderEdit::Replace(resolved)));
    }
    if let Some((add, remove)) = &request.folder_delta {
        let mut remove_ids = HashSet::with_capacity(remove.len());
        for folder in remove {
            match resolve_folder_ref(db, folder) {
                Ok(Some(id)) => {
                    remove_ids.insert(FolderId(id));
                }
                Ok(None) => {}
                Err(err) if err.status.is_server_error() => return Err(err),
                Err(err) => return Ok(Err((err.status, err.message))),
            }
        }
        let mut add_ids = Vec::with_capacity(add.len());
        for folder in add {
            match resolve_folder_ref(db, folder) {
                Ok(Some(id)) => {
                    if !add_ids.contains(&FolderId(id)) {
                        add_ids.push(FolderId(id));
                    }
                }
                Ok(None) => {
                    return Ok(Err((
                        StatusCode::NOT_FOUND,
                        format!("folder {folder} not found"),
                    )));
                }
                Err(err) if err.status.is_server_error() => return Err(err),
                Err(err) => return Ok(Err((err.status, err.message))),
            }
        }
        return Ok(Ok(BatchFolderEdit::Delta {
            add: add_ids,
            remove: remove_ids,
        }));
    }
    Ok(Ok(BatchFolderEdit::None))
}

/// Resolves (and lazily inserts on first use) all tag names needed for `request.tags` or
/// `request.tag_delta` once per batch, so failing batches never create orphan tags and valid
/// batches never repeat tag lookups per item.
enum BatchTagCache {
    Uninitialized,
    Replace(Vec<TagAssignment>),
    Delta(Vec<(String, TagAssignment)>),
}

impl BatchTagCache {
    fn resolve_names(
        tx: &rusqlite::Transaction<'_>,
        names: &[String],
    ) -> Result<HashMap<String, TagId>, ApiError> {
        let mut by_name = HashMap::with_capacity(names.len());
        if names.is_empty() {
            return Ok(by_name);
        }
        let names_json = serde_json::to_string(names)
            .map_err(|e| ApiError::internal(format!("encode tag names: {e}")))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT name, id FROM tags WHERE name IN (SELECT value FROM json_each(?1))",
                )
                .map_err(sql_err("read tag ids"))?;
            let rows = stmt
                .query_map([names_json], |row| {
                    Ok((row.get::<_, String>(0)?, TagId(row.get(1)?)))
                })
                .map_err(sql_err("read tag ids"))?;
            for row in rows {
                let (name, id) = row.map_err(sql_err("read tag ids"))?;
                by_name.insert(name, id);
            }
        }
        for name in names {
            if by_name.contains_key(name) {
                continue;
            }
            tx.prepare_cached("INSERT OR IGNORE INTO tags (name, group_id) VALUES (?1, NULL)")
                .and_then(|mut stmt| stmt.execute([name]))
                .map_err(sql_err("insert tag"))?;
            let tag_id: u32 = tx
                .prepare_cached("SELECT id FROM tags WHERE name = ?1")
                .and_then(|mut stmt| stmt.query_row([name], |row| row.get(0)))
                .map_err(sql_err("read tag id"))?;
            by_name.insert(name.clone(), TagId(tag_id));
        }
        Ok(by_name)
    }

    fn ensure_loaded(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        request: &ItemUpdateRequest,
    ) -> Result<(), ApiError> {
        if !matches!(self, Self::Uninitialized) {
            return Ok(());
        }
        let tag_ts = now_ms();
        if let Some(tag_names) = &request.tags {
            let mut unique = Vec::with_capacity(tag_names.len());
            let mut seen = HashSet::new();
            for name in tag_names {
                let trimmed = name.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                    unique.push(trimmed.to_string());
                }
            }
            let ids = Self::resolve_names(tx, &unique)?;
            let assignments = unique
                .into_iter()
                .map(|name| TagAssignment {
                    tag_id: ids[&name],
                    suggested: false,
                    provenance: Provenance {
                        source: "eagle-api".to_string(),
                        updated_at_ms: tag_ts,
                        confidence_bps: None,
                    },
                })
                .collect();
            *self = Self::Replace(assignments);
        } else if let Some((add, _)) = &request.tag_delta {
            let provenance_source = request
                .tag_source
                .as_ref()
                .map_or("mobile", |source| source.source.as_str());
            let default_conf = request
                .tag_source
                .as_ref()
                .and_then(|source| source.confidence_bps);
            let mut unique = Vec::with_capacity(add.len());
            let mut entries = Vec::with_capacity(add.len());
            let mut seen = HashSet::new();
            for entry in add {
                let trimmed = entry.name.trim();
                if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
                    continue;
                }
                let name = trimmed.to_string();
                unique.push(name.clone());
                entries.push((name, entry.confidence_bps.or(default_conf)));
            }
            let ids = Self::resolve_names(tx, &unique)?;
            let templates = entries
                .into_iter()
                .map(|(name, confidence_bps)| {
                    let tag_id = ids[&name];
                    (
                        name,
                        TagAssignment {
                            tag_id,
                            suggested: false,
                            provenance: Provenance {
                                source: provenance_source.to_string(),
                                updated_at_ms: tag_ts,
                                confidence_bps,
                            },
                        },
                    )
                })
                .collect();
            *self = Self::Delta(templates);
        }
        Ok(())
    }
}

fn item_batch_update_impl(
    state: &DaemonState,
    caller: Caller,
    body: &Value,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let ids = match body.get("ids") {
        Some(Value::Array(ids)) => ids,
        _ => return Err(ApiError::bad_request("ids must be an array of item ids")),
    };
    if !(1..=MAX_BATCH_UPDATE_ITEMS).contains(&ids.len()) {
        return Err(ApiError::bad_request(format!(
            "A call carries 1 to {MAX_BATCH_UPDATE_ITEMS} ids"
        )));
    }
    let mut raws = Vec::with_capacity(ids.len());
    for id in ids {
        let raw = item_id_from_json(&json!({ "id": id }))
            .ok_or_else(|| ApiError::bad_request("ids must hold item ids"))?;
        raws.push(raw);
    }
    let update = body
        .get("update")
        .filter(|update| update.is_object())
        .ok_or_else(|| ApiError::bad_request("update must be an object"))?;
    if update.get("id").is_some() || update.get("imageEdit").is_some() {
        return Err(ApiError::bad_request(
            "update holds item fields only (no id, no imageEdit)",
        ));
    }
    let request = ItemUpdateRequest::parse(update, caller)?;

    let db = lock_db_writable(state)?;
    let locked_folders = state
        .locked_folder_set_for(&db, current_session_id())
        .map_err(storage)?;
    let tx = begin_item_update(&db)?;
    let timestamp = phoenix_db::items::next_item_stamp(&tx, now_ms()).map_err(storage)?;

    let resolved_ids = resolve_item_id_vec(&db, &raws)?;
    let mut unique_ids = Vec::with_capacity(resolved_ids.len());
    let mut seen_ids = HashSet::with_capacity(resolved_ids.len());
    for id in resolved_ids.iter().flatten().copied() {
        if seen_ids.insert(id) {
            unique_ids.push(id);
        }
    }

    let touches_tags = request.tags.is_some() || request.tag_delta.is_some();
    let touches_folders = request.folders.is_some() || request.folder_delta.is_some();
    let need_folders = touches_folders || !locked_folders.is_empty();
    let need_existing_modified = !request.touches_other_fields();

    let mut modified_at_by_id: HashMap<u32, i64> = HashMap::new();
    let mut initial_folders: HashMap<u32, Vec<FolderId>> = HashMap::new();
    let mut initial_tags: HashMap<u32, Vec<TagAssignment>> = HashMap::new();

    if !unique_ids.is_empty() && (need_existing_modified || need_folders || touches_tags) {
        let unique_json = serde_json::to_string(&unique_ids)
            .map_err(|e| ApiError::internal(format!("encode batch item ids: {e}")))?;
        if need_existing_modified {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT id, modified_at_ms FROM items
                     WHERE id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(sql_err("read batch modified timestamps"))?;
            let rows = stmt
                .query_map([&unique_json], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(sql_err("read batch modified timestamps"))?;
            for row in rows {
                let (id, modified_at) = row.map_err(sql_err("read batch modified timestamps"))?;
                modified_at_by_id.insert(id, modified_at);
            }
        }
        if need_folders {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT item_id, folder_id FROM item_folders
                     WHERE item_id IN (SELECT value FROM json_each(?1))
                     ORDER BY item_id, position, folder_id",
                )
                .map_err(sql_err("read batch item folders"))?;
            let rows = stmt
                .query_map([&unique_json], |row| {
                    Ok((row.get::<_, u32>(0)?, FolderId(row.get(1)?)))
                })
                .map_err(sql_err("read batch item folders"))?;
            for row in rows {
                let (item_id, folder_id) = row.map_err(sql_err("read batch item folders"))?;
                initial_folders.entry(item_id).or_default().push(folder_id);
            }
        }
        if touches_tags {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT item_id, tag_id, suggested, source, updated_at_ms, confidence_bps
                     FROM item_tags
                     WHERE item_id IN (SELECT value FROM json_each(?1))
                     ORDER BY item_id, tag_id",
                )
                .map_err(sql_err("read batch item tags"))?;
            let rows = stmt
                .query_map([&unique_json], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        TagAssignment {
                            tag_id: TagId(row.get(1)?),
                            suggested: row.get(2)?,
                            provenance: Provenance {
                                source: row.get(3)?,
                                updated_at_ms: row.get(4)?,
                                confidence_bps: row.get(5)?,
                            },
                        },
                    ))
                })
                .map_err(sql_err("read batch item tags"))?;
            for row in rows {
                let (item_id, assignment) = row.map_err(sql_err("read batch item tags"))?;
                initial_tags.entry(item_id).or_default().push(assignment);
            }
        }
    }

    let folder_edit = if touches_folders {
        pre_resolve_batch_folders(&db, &request)?
    } else {
        Ok(BatchFolderEdit::None)
    };

    let mut remove_tag_ids: HashSet<u32> = HashSet::new();
    if let Some((_, remove)) = &request.tag_delta
        && !remove.is_empty()
    {
        let mut seen_remove = HashSet::with_capacity(remove.len());
        let mut stmt = tx
            .prepare_cached("SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE")
            .map_err(sql_err("read tag id"))?;
        for name in remove {
            let trimmed = name.trim();
            if !seen_remove.insert(trimmed) {
                continue;
            }
            let rows = stmt
                .query_map([trimmed], |row| row.get::<_, u32>(0))
                .map_err(sql_err("read tag id"))?;
            for row in rows {
                remove_tag_ids.insert(row.map_err(sql_err("read tag id"))?);
            }
        }
    }

    let mut current_folders = if touches_folders {
        initial_folders.clone()
    } else {
        HashMap::new()
    };
    let mut current_tags = if touches_tags {
        initial_tags.clone()
    } else {
        HashMap::new()
    };
    let mut tag_cache = BatchTagCache::Uninitialized;

    let mut results = Vec::with_capacity(raws.len());
    let mut written_count = 0usize;
    let mut dirty_ids = Vec::new();
    let mut dirty_seen = HashSet::new();

    for (raw, resolved) in raws.iter().zip(&resolved_ids) {
        let Some(id) = *resolved else {
            results.push(json!({
                "id": raw,
                "status": StatusCode::NOT_FOUND.as_u16(),
                "error": format!("item {raw} not found"),
            }));
            continue;
        };

        let cur_folders_slice: &[FolderId] = if touches_folders {
            current_folders.get(&id).map_or(&[], Vec::as_slice)
        } else {
            initial_folders.get(&id).map_or(&[], Vec::as_slice)
        };
        if !locked_folders.is_empty()
            && cur_folders_slice
                .iter()
                .any(|fid| locked_folders.contains(fid))
        {
            results.push(json!({
                "id": raw,
                "status": StatusCode::FORBIDDEN.as_u16(),
                "error": FORBID_LOCKED_FOLDER,
            }));
            continue;
        }

        let next_folders = if touches_folders {
            let resolved_edit = match &folder_edit {
                Ok(edit) => edit,
                Err((status, message)) => {
                    results.push(json!({
                        "id": raw,
                        "status": status.as_u16(),
                        "error": message,
                    }));
                    continue;
                }
            };
            let next = match resolved_edit {
                BatchFolderEdit::None => cur_folders_slice.to_vec(),
                BatchFolderEdit::Replace(target) => target.clone(),
                BatchFolderEdit::Delta { add, remove } => {
                    let mut next: Vec<FolderId> = cur_folders_slice
                        .iter()
                        .copied()
                        .filter(|fid| !remove.contains(fid))
                        .collect();
                    for &fid in add {
                        if !next.contains(&fid) {
                            next.push(fid);
                        }
                    }
                    next
                }
            };
            if !locked_folders.is_empty() && next.iter().any(|fid| locked_folders.contains(fid)) {
                results.push(json!({
                    "id": raw,
                    "status": StatusCode::FORBIDDEN.as_u16(),
                    "error": FORBID_LOCKED_FOLDER,
                }));
                continue;
            }
            Some(next)
        } else {
            None
        };

        let (next_tags, tags_added) = if touches_tags {
            tag_cache.ensure_loaded(&tx, &request)?;
            let cur_tags_slice: &[TagAssignment] = current_tags.get(&id).map_or(&[], Vec::as_slice);
            match &tag_cache {
                BatchTagCache::Replace(target) => (Some(target.clone()), None),
                BatchTagCache::Delta(templates) => {
                    let mut next: Vec<TagAssignment> = if remove_tag_ids.is_empty() {
                        cur_tags_slice.to_vec()
                    } else {
                        cur_tags_slice
                            .iter()
                            .filter(|assigned| !remove_tag_ids.contains(&assigned.tag_id.0))
                            .cloned()
                            .collect()
                    };
                    let mut added_names = Vec::new();
                    for (name, template) in templates {
                        match next
                            .iter_mut()
                            .find(|assigned| assigned.tag_id == template.tag_id)
                        {
                            Some(existing)
                                if existing.suggested && request.tag_source.is_none() =>
                            {
                                *existing = template.clone();
                                added_names.push(name.clone());
                            }
                            Some(_) => {}
                            None => {
                                next.push(template.clone());
                                added_names.push(name.clone());
                            }
                        }
                    }
                    (Some(next), Some(added_names))
                }
                BatchTagCache::Uninitialized => unreachable!("tag_cache loaded"),
            }
        } else {
            (None, None)
        };

        let same_folders = next_folders
            .as_deref()
            .is_none_or(|next| next == cur_folders_slice);
        let cur_tags_slice: &[TagAssignment] = current_tags.get(&id).map_or(&[], Vec::as_slice);
        let same_tags = next_tags
            .as_deref()
            .is_none_or(|next| next == cur_tags_slice);

        if !request.touches_other_fields() && same_folders && same_tags {
            let modified_at = modified_at_by_id.get(&id).copied().unwrap_or(0);
            let mut result = json!({
                "id": raw,
                "updated": false,
                "modifiedAt": modified_at,
            });
            if let Some(added) = &tags_added {
                result["tagsAdded"] = json!(added);
            }
            results.push(result);
            continue;
        }

        if let Some(next) = next_folders
            && !same_folders
        {
            current_folders.insert(id, next);
        }
        if let Some(next) = next_tags
            && !same_tags
        {
            current_tags.insert(id, next);
        }
        if need_existing_modified {
            modified_at_by_id.insert(id, timestamp);
        }
        written_count += 1;
        if dirty_seen.insert(id) {
            dirty_ids.push(id);
        }
        let mut result = json!({
            "id": raw,
            "updated": true,
            "modifiedAt": timestamp,
        });
        if let Some(added) = &tags_added {
            result["tagsAdded"] = json!(added);
        }
        results.push(result);
    }

    if dirty_ids.is_empty() {
        drop(tx);
    } else {
        let changes_before = db.conn().total_changes();

        if touches_folders {
            let mut del_folder = tx
                .prepare_cached("DELETE FROM item_folders WHERE item_id = ?1 AND folder_id = ?2")
                .map_err(sql_err("prepare remove item folder"))?;
            let mut ins_folder = tx
                .prepare_cached(
                    "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?3)",
                )
                .map_err(sql_err("prepare insert item folder"))?;
            let mut upd_folder = tx
                .prepare_cached(
                    "UPDATE item_folders SET position = ?3 WHERE item_id = ?1 AND folder_id = ?2",
                )
                .map_err(sql_err("prepare reorder item folder"))?;

            for &id in &dirty_ids {
                let prev = initial_folders.get(&id).map_or(&[][..], Vec::as_slice);
                let next = current_folders.get(&id).map_or(&[][..], Vec::as_slice);
                if prev == next {
                    continue;
                }
                let next_pos: HashMap<FolderId, usize> =
                    next.iter().enumerate().map(|(i, &f)| (f, i)).collect();
                let prev_pos: HashMap<FolderId, usize> =
                    prev.iter().enumerate().map(|(i, &f)| (f, i)).collect();
                for &fid in prev {
                    if !next_pos.contains_key(&fid) {
                        del_folder
                            .execute(rusqlite::params![id, fid.0])
                            .map_err(sql_err("remove item folder"))?;
                    }
                }
                for (pos, &fid) in next.iter().enumerate() {
                    match prev_pos.get(&fid) {
                        None => {
                            ins_folder
                                .execute(rusqlite::params![id, fid.0, pos as i64])
                                .map_err(sql_err("insert item folder"))?;
                        }
                        Some(&old_pos) if old_pos != pos => {
                            upd_folder
                                .execute(rusqlite::params![id, fid.0, pos as i64])
                                .map_err(sql_err("reorder item folder"))?;
                        }
                        Some(_) => {}
                    }
                }
            }
        }

        if touches_tags {
            let mut del_tag = tx
                .prepare_cached("DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2")
                .map_err(sql_err("prepare remove item tag"))?;
            let mut save_tag = tx
                .prepare_cached(
                    "INSERT INTO item_tags(item_id,tag_id,suggested,source,updated_at_ms,confidence_bps)
                     VALUES(?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(item_id,tag_id) DO UPDATE SET
                       suggested=excluded.suggested,source=excluded.source,
                       updated_at_ms=excluded.updated_at_ms,confidence_bps=excluded.confidence_bps",
                )
                .map_err(sql_err("prepare save item tag"))?;
            let mut tag_changed_ids = Vec::new();
            for &id in &dirty_ids {
                let prev = initial_tags.get(&id).map_or(&[][..], Vec::as_slice);
                let next = current_tags.get(&id).map_or(&[][..], Vec::as_slice);
                if prev == next {
                    continue;
                }
                tag_changed_ids.push(id);
                let keep: HashSet<TagId> = next.iter().map(|t| t.tag_id).collect();
                for old in prev {
                    if !keep.contains(&old.tag_id) {
                        del_tag
                            .execute(rusqlite::params![id, old.tag_id.0])
                            .map_err(sql_err("remove item tag"))?;
                    }
                }
                for tag in next {
                    if let Ok(at) = prev.binary_search_by_key(&tag.tag_id.0, |old| old.tag_id.0)
                        && &prev[at] == tag
                    {
                        continue;
                    }
                    save_tag
                        .execute(rusqlite::params![
                            id,
                            tag.tag_id.0,
                            tag.suggested,
                            tag.provenance.source,
                            tag.provenance.updated_at_ms,
                            tag.provenance.confidence_bps,
                        ])
                        .map_err(sql_err("save item tag"))?;
                }
            }
            if !tag_changed_ids.is_empty() {
                let changed_json = serde_json::to_string(&tag_changed_ids)
                    .map_err(|e| ApiError::internal(format!("encode tag-changed item ids: {e}")))?;
                tx.prepare_cached(
                    "UPDATE items SET tags_text = COALESCE((
                         SELECT group_concat(name, ' ') FROM (
                             SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id
                             WHERE it.item_id = items.id ORDER BY t.name
                         )
                     ), '') WHERE id IN (SELECT value FROM json_each(?1))",
                )
                .and_then(|mut stmt| stmt.execute([changed_json]))
                .map_err(sql_err("refresh batch tags_text"))?;
            }
        }

        // One single UPDATE for modified_at_ms and any requested scalar columns across all dirty
        // items (touching only the modified columns so FTS5 and sync triggers stay silent on
        // untouched fields).
        let mut set_clauses: Vec<String> = Vec::with_capacity(8);
        let mut params: Vec<rusqlite::types::Value> = Vec::with_capacity(9);
        let mut push_col = |col: &str, val: rusqlite::types::Value| {
            let idx = params.len() + 1;
            set_clauses.push(format!("{col} = ?{idx}"));
            params.push(val);
        };
        push_col("modified_at_ms", rusqlite::types::Value::Integer(timestamp));
        if let Some(name) = &request.name {
            push_col("name", rusqlite::types::Value::Text(name.clone()));
        }
        let clamped_rating = request
            .star
            .map(|star| clamp_rating(u8::try_from(star).unwrap_or(u8::MAX)));
        if let Some(rating) = clamped_rating {
            push_col("rating", rusqlite::types::Value::Integer(i64::from(rating)));
        }
        if let Some(favourite) = request.favourite {
            push_col(
                "favourite",
                rusqlite::types::Value::Integer(i64::from(favourite)),
            );
        }
        if let Some(seen) = request.seen {
            push_col("seen", rusqlite::types::Value::Integer(i64::from(seen)));
        }
        if let Some(trash) = request.trash {
            push_col(
                "trashed_at_ms",
                if trash {
                    rusqlite::types::Value::Integer(timestamp)
                } else {
                    rusqlite::types::Value::Null
                },
            );
        }
        if let Some(url) = &request.url {
            push_col(
                "url",
                match url {
                    Some(v) => rusqlite::types::Value::Text(v.clone()),
                    None => rusqlite::types::Value::Null,
                },
            );
        }
        if let Some(annotation) = &request.annotation {
            push_col(
                "annotation",
                match annotation {
                    Some(v) => rusqlite::types::Value::Text(v.clone()),
                    None => rusqlite::types::Value::Null,
                },
            );
        }
        let dirty_json = serde_json::to_string(&dirty_ids)
            .map_err(|e| ApiError::internal(format!("encode dirty item ids: {e}")))?;
        let ids_param_idx = params.len() + 1;
        params.push(rusqlite::types::Value::Text(dirty_json));
        let sql = format!(
            "UPDATE items SET {} WHERE id IN (SELECT value FROM json_each(?{ids_param_idx}))",
            set_clauses.join(", ")
        );
        tx.prepare_cached(&sql)
            .and_then(|mut stmt| stmt.execute(rusqlite::params_from_iter(params.iter())))
            .map_err(sql_err("update batch items"))?;

        let row_changes = db.conn().total_changes() - changes_before;
        tx.commit().map_err(sql_err("commit batch update"))?;
        if touches_folders {
            let lock_snap = state.folder_lock_snapshot(&db).map_err(storage)?;
            if !lock_snap.all_protected_ids.is_empty() {
                let protected: HashSet<FolderId> =
                    lock_snap.all_protected_ids.iter().copied().collect();
                let mut evictions = Vec::new();
                for &id in &dirty_ids {
                    let was_protected = initial_folders
                        .get(&id)
                        .is_some_and(|fs| fs.iter().any(|f| protected.contains(f)));
                    let now_protected = current_folders
                        .get(&id)
                        .is_some_and(|fs| fs.iter().any(|f| protected.contains(f)));
                    if !was_protected
                        && now_protected
                        && let Ok(eid) = db.conn().query_row(
                            "SELECT eagle_id FROM items WHERE id = ?1",
                            [i64::from(id)],
                            |r| r.get::<_, String>(0),
                        )
                    {
                        evictions.push((id, timestamp, eid));
                    }
                }
                if !evictions.is_empty() {
                    state.record_vault_evictions(evictions);
                }
            }
        }
        if request.trash.is_none() {
            // As on the single route: metadata writes must not invalidate image search.
            state.similarity_cache.metadata_write(row_changes);
        }
        let patches: Vec<phoenix_index::ItemMetadataPatch<'_>> = dirty_ids
            .iter()
            .map(|&id| phoenix_index::ItemMetadataPatch {
                id: ItemId(id),
                modified_at_ms: timestamp,
                name: request.name.as_deref(),
                rating: clamped_rating,
                favourite: request.favourite,
                seen: request.seen,
                trashed: request.trash,
                tags: touches_tags.then(|| {
                    (
                        initial_tags.get(&id).map_or(&[][..], Vec::as_slice),
                        current_tags.get(&id).map_or(&[][..], Vec::as_slice),
                    )
                }),
                folders: touches_folders.then(|| {
                    (
                        initial_folders.get(&id).map_or(&[][..], Vec::as_slice),
                        current_folders.get(&id).map_or(&[][..], Vec::as_slice),
                    )
                }),
            })
            .collect();
        state.index_items_patched(&db, &patches);
    }
    drop(db);
    Ok(json!({
        "requested": raws.len(),
        "updated": written_count,
        "results": results,
    }))
}

/// The names to add and the names to remove.
type ListDelta = (Vec<String>, Vec<String>);

/// `addTags` / `removeTags` (or the folder pair): both optional, and never together with the
/// absolute list they would contradict.
fn list_delta(
    body: &Value,
    add_key: &str,
    remove_key: &str,
    absolute_key: &str,
) -> Result<Option<ListDelta>, ApiError> {
    let add = string_list_field(body, add_key)?;
    let remove = string_list_field(body, remove_key)?;
    if add.is_none() && remove.is_none() {
        return Ok(None);
    }
    if body.get(absolute_key).is_some_and(|value| !value.is_null()) {
        return Err(ApiError::bad_request(format!(
            "Send either {absolute_key} or {add_key}/{remove_key}, not both"
        )));
    }
    Ok(Some((add.unwrap_or_default(), remove.unwrap_or_default())))
}

/// `addTags` / `removeTags` of a request, with `addTags` entries parsed (see
/// [`parse_tag_entries`]); never together with the absolute `tags` list they would contradict.
type TagDelta = (Vec<TagEntry>, Vec<String>);

fn tag_list_delta(body: &Value, caller: Caller) -> Result<Option<TagDelta>, ApiError> {
    let add = parse_tag_entries(body, "addTags", caller)?;
    let remove = string_list_field(body, "removeTags")?;
    if add.is_none() && remove.is_none() {
        return Ok(None);
    }
    if body.get("tags").is_some_and(|value| !value.is_null()) {
        return Err(ApiError::bad_request(
            "Send either tags or addTags/removeTags, not both",
        ));
    }
    Ok(Some((add.unwrap_or_default(), remove.unwrap_or_default())))
}

/// Removes, then adds: a name in both lists ends up on the item. Returns the names that were
/// really added to the item.
///
/// Without a `source` (a phone, an older client) the tags are stamped `mobile`, and a tag the
/// item only had as a suggestion becomes a real one. With a trusted caller's `source` an
/// assignment the item already has, confirmed or suggested, is never touched: its provenance
/// (a person's tag, an earlier model's) stays as it is, and the name is not reported as added.
fn apply_tag_delta(
    db: &PhoenixDb,
    item: &mut Item,
    add: &[TagEntry],
    remove: &[String],
    source: Option<&TagSource>,
) -> Result<Vec<String>, ApiError> {
    for name in remove {
        // Tag names match without regard to case, as they do in a search; a vocabulary may
        // hold two tags that differ only in case, and both go.
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE")
            .map_err(sql_err("read tag id"))?;
        let ids: Vec<u32> = stmt
            .query_map([name.trim()], |row| row.get(0))
            .map_err(sql_err("read tag id"))?
            .collect::<Result<_, _>>()
            .map_err(sql_err("read tag id"))?;
        item.tags
            .retain(|assigned| !ids.contains(&assigned.tag_id.0));
    }
    let mut added_names = Vec::new();
    let mut seen = HashSet::new();
    for entry in add {
        let name = entry.name.trim();
        if name.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        let provenance_source = source.map_or("mobile", |source| source.source.as_str());
        let mut added = replace_tags(db, &[name.to_string()], provenance_source)?
            .pop()
            .ok_or_else(|| ApiError::internal("tag was not resolved"))?;
        added.provenance.confidence_bps = entry
            .confidence_bps
            .or_else(|| source.and_then(|source| source.confidence_bps));
        match item
            .tags
            .iter_mut()
            .find(|assigned| assigned.tag_id == added.tag_id)
        {
            Some(existing) if existing.suggested && source.is_none() => {
                *existing = added;
                added_names.push(name.to_string());
            }
            Some(_) => {}
            None => {
                item.tags.push(added);
                added_names.push(name.to_string());
            }
        }
    }
    Ok(added_names)
}

/// A folder named by its external id, its numeric id, or, failing both, its name (which must
/// be unambiguous).
fn resolve_folder_ref(db: &PhoenixDb, raw: &str) -> Result<Option<u32>, ApiError> {
    if let Some(id) = resolve_folder_id(db, raw)? {
        return Ok(Some(id));
    }
    let mut stmt = db
        .conn()
        .prepare_cached("SELECT id FROM folders WHERE name = ?1 COLLATE NOCASE LIMIT 2")
        .map_err(sql_err("look up folder name"))?;
    let ids: Vec<u32> = stmt
        .query_map([raw.trim()], |row| row.get(0))
        .map_err(sql_err("look up folder name"))?
        .collect::<Result<_, _>>()
        .map_err(sql_err("look up folder name"))?;
    match ids.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(*id)),
        _ => Err(ApiError::bad_request(format!(
            "Folder name {raw} is ambiguous; use its id"
        ))),
    }
}

/// Removes, then adds. A folder to remove that does not exist is already gone; one to add must.
fn apply_folder_delta(
    db: &PhoenixDb,
    item: &mut Item,
    add: &[String],
    remove: &[String],
) -> Result<(), ApiError> {
    for folder in remove {
        if let Some(id) = resolve_folder_ref(db, folder)? {
            item.folders.retain(|filed| filed.0 != id);
        }
    }
    for folder in add {
        let id = resolve_folder_ref(db, folder)?
            .ok_or_else(|| ApiError::not_found(format!("folder {folder} not found")))?;
        if !item.folders.contains(&FolderId(id)) {
            item.folders.push(FolderId(id));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Thumbnail
// ---------------------------------------------------------------------------------------------

const SVG_THUMB_MIN_EDGE: u32 = 512;
const SVG_THUMB_MAX_EDGE: u32 = 1536;
const PSD_THUMB_MAX_EDGE: u32 = 1536;
const PSD_THUMB_JPEG_QUALITY: u8 = 85;
const RAW_THUMB_MAX_EDGE: u32 = 1536;
const RAW_THUMB_JPEG_QUALITY: u8 = 85;
const FONT_THUMB_MAX_EDGE: u32 = 768;
const MODEL3D_THUMB_MAX_EDGE: u32 = 768;
const PDF_PAGE_MAX_EDGE: u32 = 1600;
const SVG_RENDER_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const PSD_RENDER_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const RAW_RENDER_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const FONT_RENDER_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MODEL3D_RENDER_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const PDF_RENDER_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const MAX_SINGLE_FLIGHT_RETRIES: usize = 4;

fn service_unavailable_retry_after(message: &str, retry_after_secs: &'static str) -> Response {
    let mut resp = ApiError::new(StatusCode::SERVICE_UNAVAILABLE, message).into_response();
    resp.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(retry_after_secs),
    );
    resp
}

fn render_failure_response(err: crate::render_cache::RenderFailure) -> Response {
    match err {
        crate::render_cache::RenderFailure::NotFound(msg) => {
            ApiError::not_found(msg).into_response()
        }
        crate::render_cache::RenderFailure::Internal(msg) => {
            ApiError::internal(msg).into_response()
        }
        crate::render_cache::RenderFailure::Busy {
            message,
            retry_after,
        } => service_unavailable_retry_after(message, retry_after),
    }
}

struct CoalescedRenderSpec {
    cache_key: String,
    mem_cache: Arc<
        std::sync::Mutex<
            crate::render_cache::ByteLruCache<String, crate::render_cache::CachedRender>,
        >,
    >,
    flight: Arc<
        crate::render_cache::SingleFlight<
            String,
            crate::render_cache::CachedRender,
            crate::render_cache::RenderFailure,
        >,
    >,
    disk_cache: Option<Arc<crate::render_cache::DiskRenderCache>>,
    semaphore: Arc<tokio::sync::Semaphore>,
    acquire_timeout: std::time::Duration,
    busy_message: &'static str,
    busy_retry_after: &'static str,
    closed_message: &'static str,
}

/// Coalesces concurrent identical **non-protected** render requests through [`SingleFlight`],
/// checking the in-memory [`ByteLruCache`] and optional [`DiskRenderCache`] before consuming a
/// render semaphore permit, and keeping the blocking render + cache write alive if the leader
/// HTTP request disconnects mid-render so live followers still receive the result.
async fn render_coalesced<F>(
    spec: CoalescedRenderSpec,
    render: F,
) -> Result<crate::render_cache::CachedRender, crate::render_cache::RenderFailure>
where
    F: FnOnce() -> Result<crate::render_cache::CachedRender, crate::render_cache::RenderFailure>
        + Send
        + 'static,
{
    use crate::render_cache::{FlightRole, FlightWaitOutcome, RenderFailure};

    let mut render_opt = Some(render);
    for _ in 0..MAX_SINGLE_FLIGHT_RETRIES {
        if let Some(hit) = spec
            .mem_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&spec.cache_key)
        {
            return Ok(hit);
        }

        match spec.flight.begin(spec.cache_key.clone()) {
            FlightRole::Follower(waiter) => match waiter.wait().await {
                FlightWaitOutcome::Ready(result) => return result,
                FlightWaitOutcome::Aborted => continue,
            },
            FlightRole::Leader(guard) => {
                if let Some(hit) = spec
                    .mem_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&spec.cache_key)
                {
                    guard.finish(Ok(hit.clone()));
                    return Ok(hit);
                }

                // Check bounded disk cache BEFORE acquiring a render permit so daemon-restart
                // disk hits never contend on render concurrency permits.
                if let Some(disk) = spec.disk_cache.clone() {
                    let key = spec.cache_key.clone();
                    if let Ok(Some(hit)) = tokio::task::spawn_blocking(move || disk.get(&key)).await
                    {
                        spec.mem_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(spec.cache_key.clone(), hit.clone());
                        guard.finish(Ok(hit.clone()));
                        return Ok(hit);
                    }
                }

                let permit = match tokio::time::timeout(
                    spec.acquire_timeout,
                    spec.semaphore.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        let err = RenderFailure::Internal(spec.closed_message.to_string());
                        guard.finish(Err(err.clone()));
                        return Err(err);
                    }
                    Err(_) => {
                        let err = RenderFailure::Busy {
                            message: spec.busy_message,
                            retry_after: spec.busy_retry_after,
                        };
                        guard.finish(Err(err.clone()));
                        return Err(err);
                    }
                };

                if let Some(hit) = spec
                    .mem_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&spec.cache_key)
                {
                    drop(permit);
                    guard.finish(Ok(hit.clone()));
                    return Ok(hit);
                }

                let render_fn = render_opt
                    .take()
                    .expect("single-flight leader consumes render closure once");
                let mem_cache = std::sync::Arc::clone(&spec.mem_cache);
                let disk_cache = spec.disk_cache.clone();
                let cache_key = spec.cache_key.clone();

                let join = spawn_blocking_with_caller(move || {
                    let outcome = render_fn();
                    // Release the render concurrency permit before writing caches / enforcing disk
                    // budget so waiting render jobs do not queue behind disk I/O.
                    drop(permit);
                    if let Ok(ref rendered) = outcome {
                        mem_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(cache_key.clone(), rendered.clone());
                        if let Some(disk) = disk_cache {
                            disk.put(&cache_key, rendered);
                        }
                    }
                    guard.finish(outcome.clone());
                    outcome
                })
                .await;

                return match join {
                    Ok(result) => result,
                    Err(err) => Err(RenderFailure::Internal(format!("api worker failed: {err}"))),
                };
            }
        }
    }

    Err(RenderFailure::Busy {
        message: spec.busy_message,
        retry_after: spec.busy_retry_after,
    })
}

/// `GET /api/item/pdf-info?id=` — returns `{ "pageCount": N }` for a PDF item with `ETag`,
/// `304 Not Modified`, and bounded in-memory caching inside `spawn_blocking`. Password-protected
/// items bypass shared caching and return `Cache-Control: no-store`.
pub async fn item_pdf_info(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(raw) = params.get("id").cloned() else {
        return ApiError::bad_request("missing id").into_response();
    };
    let if_none_match: Vec<HeaderValue> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let work = move || -> Result<(String, bool, Option<usize>), ApiError> {
        let (item_id, path, protected) =
            crate::original::source_path_with_protection(&state, &raw)?;
        let meta = std::fs::metadata(&path)
            .map_err(|err| ApiError::internal(format!("stat pdf: {err}")))?;
        let base_etag = crate::original::file_etag(&meta);
        let etag = format!("\"{}-pdf-info\"", base_etag.trim_matches('"'));
        if !protected
            && if_none_match
                .iter()
                .any(|value| crate::original::etag_matches(value, &etag))
        {
            return Ok((etag, protected, None));
        }
        let cache_key = format!("{}|{etag}", path.display());
        if !protected
            && let Some(pages) = state
                .pdf_info_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&cache_key)
        {
            return Ok((etag, protected, Some(pages)));
        }
        let pages = phoenix_media::decode::inspect_pdf_page_count(&path)
            .ok_or_else(|| ApiError::bad_request("item is not a readable PDF document"))?;
        if protected {
            let db = read_db(&state)?;
            ensure_item_unlocked(&state, &db, current_session_id(), item_id)?;
        } else {
            state
                .pdf_info_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(cache_key, pages);
        }
        Ok((etag, protected, Some(pages)))
    };
    match spawn_blocking_with_caller(work).await {
        Ok(Ok((etag, protected, None))) => {
            let mut resp = StatusCode::NOT_MODIFIED.into_response();
            let headers = resp.headers_mut();
            if let Ok(val) = HeaderValue::from_str(&etag) {
                headers.insert(header::ETAG, val);
            }
            let cc = if protected {
                "no-store"
            } else {
                "private, no-cache"
            };
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
            crate::original::harden(headers, false);
            resp
        }
        Ok(Ok((etag, protected, Some(pages)))) => {
            let mut resp = success(json!({ "pageCount": pages })).into_response();
            let headers = resp.headers_mut();
            if let Ok(val) = HeaderValue::from_str(&etag) {
                headers.insert(header::ETAG, val);
            }
            let cc = if protected {
                "no-store"
            } else {
                "private, no-cache"
            };
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
            crate::original::harden(headers, false);
            resp
        }
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("api worker failed: {err}")).into_response(),
    }
}

/// `GET /api/item/pdf-page?id=&page=1` — rasterizes one 1-based PDF page off-thread under a
/// bounded semaphore with single-flight coalescing, bounded in-memory + disk caching (for
/// non-protected items), an 8 s timeout, and `ETag` / `304`. Password-protected items bypass
/// shared memory/disk caches and send `Cache-Control: no-store`.
pub async fn item_pdf_page(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(raw) = params.get("id").cloned() else {
        return ApiError::bad_request("missing id").into_response();
    };
    let page = params
        .get("page")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);
    if page == 0 || page > 10_000 {
        return ApiError::bad_request("page must be between 1 and 10000").into_response();
    }
    let if_none_match: Vec<HeaderValue> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let prep_state = state.clone();
    let prep_raw = raw.clone();
    let prep = spawn_blocking_with_caller(move || -> Result<_, ApiError> {
        let (item_id, path, protected) =
            crate::original::source_path_with_protection(&prep_state, &prep_raw)?;
        let meta = std::fs::metadata(&path)
            .map_err(|err| ApiError::internal(format!("stat pdf: {err}")))?;
        let base_etag = crate::original::file_etag(&meta);
        let etag = format!("\"{}-p{page}\"", base_etag.trim_matches('"'));
        let cache_key = format!("pdf|{}|{etag}|{PDF_PAGE_MAX_EDGE}", path.display());
        if !protected
            && if_none_match
                .iter()
                .any(|value| crate::original::etag_matches(value, &etag))
        {
            let reply_etag = etag.clone();
            return Ok((
                item_id,
                path,
                etag,
                cache_key,
                protected,
                Some(ThumbnailReply::NotModified {
                    etag: reply_etag,
                    active: false,
                    protected,
                }),
            ));
        }
        if !protected
            && let Some(hit) = prep_state
                .pdf_page_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&cache_key)
        {
            return Ok((
                item_id,
                path,
                etag.clone(),
                cache_key,
                protected,
                Some(ThumbnailReply::BodyShared {
                    mime: hit.mime,
                    etag,
                    active: false,
                    protected: false,
                    bytes: hit.bytes,
                }),
            ));
        }
        Ok((item_id, path, etag, cache_key, protected, None))
    })
    .await;
    let (item_id, path, etag, cache_key, protected) = match prep {
        Ok(Ok((_, _, _, _, _, Some(reply)))) => return reply.into_response(),
        Ok(Ok((item_id, path, etag, cache_key, protected, None))) => {
            (item_id, path, etag, cache_key, protected)
        }
        Ok(Err(error)) => return error.into_response(),
        Err(error) => {
            return ApiError::internal(format!("api worker failed: {error}")).into_response();
        }
    };

    let render_pdf =
        move || -> Result<crate::render_cache::CachedRender, crate::render_cache::RenderFailure> {
            let img = phoenix_media::decode::render_pdf_page_image(
                &path,
                page,
                PDF_PAGE_MAX_EDGE,
                std::time::Duration::from_secs(8),
            )
            .ok_or_else(|| {
                crate::render_cache::RenderFailure::NotFound("PDF page preview unavailable".into())
            })?;
            let (mime_str, bytes) =
                phoenix_media::decode::encode_webp_or_png(&img).map_err(|err| {
                    crate::render_cache::RenderFailure::Internal(format!("encode pdf page: {err}"))
                })?;
            let mime = if mime_str == "image/webp" {
                "image/webp"
            } else {
                "image/png"
            };
            Ok(crate::render_cache::CachedRender {
                mime,
                bytes: std::sync::Arc::from(bytes),
            })
        };

    if protected {
        // Password-protected PDFs NEVER touch shared memory/disk caches or cross-session flights.
        let permit = match tokio::time::timeout(
            PDF_RENDER_ACQUIRE_TIMEOUT,
            state.pdf_render.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return ApiError::internal("pdf render semaphore closed").into_response(),
            Err(_) => {
                return service_unavailable_retry_after("PDF renderer busy; retry shortly", "5");
            }
        };
        let render_state = state.clone();
        let work = move || -> Result<ThumbnailReply, Response> {
            let _permit = permit;
            let session_id = current_session_id();
            {
                let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                ensure_item_unlocked(&render_state, &db, session_id, item_id)
                    .map_err(IntoResponse::into_response)?;
            }
            let rendered = render_pdf().map_err(render_failure_response)?;
            {
                let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                ensure_item_unlocked(&render_state, &db, session_id, item_id)
                    .map_err(IntoResponse::into_response)?;
            }
            Ok(ThumbnailReply::BodyShared {
                mime: rendered.mime,
                etag,
                active: false,
                protected: true,
                bytes: rendered.bytes,
            })
        };
        return match spawn_blocking_with_caller(work).await {
            Ok(Ok(reply)) => reply.into_response(),
            Ok(Err(resp)) => resp,
            Err(error) => ApiError::internal(format!("api worker failed: {error}")).into_response(),
        };
    }

    match render_coalesced(
        CoalescedRenderSpec {
            cache_key,
            mem_cache: std::sync::Arc::clone(&state.pdf_page_cache),
            flight: std::sync::Arc::clone(&state.pdf_page_flight),
            disk_cache: state.disk_render_cache.clone(),
            semaphore: std::sync::Arc::clone(&state.pdf_render),
            acquire_timeout: PDF_RENDER_ACQUIRE_TIMEOUT,
            busy_message: "PDF renderer busy; retry shortly",
            busy_retry_after: "5",
            closed_message: "pdf render semaphore closed",
        },
        render_pdf,
    )
    .await
    {
        Ok(rendered) => ThumbnailReply::BodyShared {
            mime: rendered.mime,
            etag,
            active: false,
            protected: false,
            bytes: rendered.bytes,
        }
        .into_response(),
        Err(err) => render_failure_response(err),
    }
}

/// `GET /api/item/thumbnail?id=` — sniffs the real image type from the bytes, because Eagle
/// stores WebP thumbnails under `*_thumbnail.png`. Sends an `ETag` and answers a matching
/// `If-None-Match` with `304 Not Modified` without reading the file. On-demand SVG/SVGZ and PSD
/// thumbnail renders encode compact WebP/JPEG previews, coalesce concurrent requests via
/// single-flight, and cache non-protected outputs in memory + `<data_dir>/render_cache/`.
/// Password-protected items bypass shared caches and send `Cache-Control: no-store`.
pub async fn item_thumbnail(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let if_none_match: Vec<HeaderValue> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let prep_state = state.clone();
    let plan = spawn_blocking_with_caller(move || {
        item_thumbnail_plan(&prep_state, &params, &if_none_match)
    })
    .await;
    match plan {
        Ok(Ok(ThumbnailPlan::Ready(reply))) => reply.into_response(),
        Ok(Ok(ThumbnailPlan::RenderSvg {
            item_id,
            path,
            etag,
            cache_key,
            protected,
        })) => {
            let render_svg = move || -> Result<crate::render_cache::CachedRender, crate::render_cache::RenderFailure> {
                let decoded = phoenix_media::svg::decode_svg_file(
                    &path,
                    SVG_THUMB_MIN_EDGE,
                    SVG_THUMB_MAX_EDGE,
                )
                .ok_or_else(|| {
                    crate::render_cache::RenderFailure::NotFound("item has no thumbnail".into())
                })?;
                let (mime, bytes) =
                    phoenix_media::decode::encode_thumbnail_webp_or_png(&decoded).map_err(
                        |err| {
                            crate::render_cache::RenderFailure::Internal(format!(
                                "encode vector thumbnail: {err}"
                            ))
                        },
                    )?;
                Ok(crate::render_cache::CachedRender {
                    mime,
                    bytes: std::sync::Arc::from(bytes),
                })
            };

            if protected {
                let permit = match tokio::time::timeout(
                    SVG_RENDER_ACQUIRE_TIMEOUT,
                    state.svg_render.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        return ApiError::internal("svg render semaphore closed").into_response();
                    }
                    Err(_) => {
                        return service_unavailable_retry_after(
                            "SVG renderer busy; retry shortly",
                            "2",
                        );
                    }
                };
                let render_state = state.clone();
                let work = move || -> Result<ThumbnailReply, Response> {
                    let _permit = permit;
                    let session_id = current_session_id();
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    let rendered = render_svg().map_err(render_failure_response)?;
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    Ok(ThumbnailReply::BodyShared {
                        mime: rendered.mime,
                        etag,
                        active: false,
                        protected: true,
                        bytes: rendered.bytes,
                    })
                };
                return match spawn_blocking_with_caller(work).await {
                    Ok(Ok(reply)) => reply.into_response(),
                    Ok(Err(resp)) => resp,
                    Err(error) => {
                        ApiError::internal(format!("api worker failed: {error}")).into_response()
                    }
                };
            }

            match render_coalesced(
                CoalescedRenderSpec {
                    cache_key,
                    mem_cache: std::sync::Arc::clone(&state.svg_thumb_cache),
                    flight: std::sync::Arc::clone(&state.svg_thumb_flight),
                    disk_cache: state.disk_render_cache.clone(),
                    semaphore: std::sync::Arc::clone(&state.svg_render),
                    acquire_timeout: SVG_RENDER_ACQUIRE_TIMEOUT,
                    busy_message: "SVG renderer busy; retry shortly",
                    busy_retry_after: "2",
                    closed_message: "svg render semaphore closed",
                },
                render_svg,
            )
            .await
            {
                Ok(rendered) => ThumbnailReply::BodyShared {
                    mime: rendered.mime,
                    etag,
                    active: false,
                    protected: false,
                    bytes: rendered.bytes,
                }
                .into_response(),
                Err(err) => render_failure_response(err),
            }
        }
        Ok(Ok(ThumbnailPlan::RenderPsd {
            item_id,
            path,
            etag,
            cache_key,
            protected,
        })) => {
            let render_psd = move || -> Result<crate::render_cache::CachedRender, crate::render_cache::RenderFailure> {
                let decoded = phoenix_media::psd::decode_psd_file(&path, PSD_THUMB_MAX_EDGE)
                    .ok_or_else(|| {
                        crate::render_cache::RenderFailure::NotFound(
                            "PSD thumbnail preview unavailable".into(),
                        )
                    })?;
                let (mime, bytes) =
                    phoenix_media::decode::encode_thumbnail_compact(
                        &decoded,
                        PSD_THUMB_JPEG_QUALITY,
                    )
                    .map_err(|err| {
                        crate::render_cache::RenderFailure::Internal(format!(
                            "encode rendered thumbnail: {err}"
                        ))
                    })?;
                Ok(crate::render_cache::CachedRender {
                    mime,
                    bytes: std::sync::Arc::from(bytes),
                })
            };

            if protected {
                let permit = match tokio::time::timeout(
                    PSD_RENDER_ACQUIRE_TIMEOUT,
                    state.psd_render.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        return ApiError::internal("psd render semaphore closed").into_response();
                    }
                    Err(_) => {
                        return service_unavailable_retry_after(
                            "PSD thumbnail renderer is busy; retry shortly",
                            "2",
                        );
                    }
                };
                let render_state = state.clone();
                let work = move || -> Result<ThumbnailReply, Response> {
                    let _permit = permit;
                    let session_id = current_session_id();
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    let rendered = render_psd().map_err(render_failure_response)?;
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    Ok(ThumbnailReply::BodyShared {
                        mime: rendered.mime,
                        etag,
                        active: false,
                        protected: true,
                        bytes: rendered.bytes,
                    })
                };
                return match spawn_blocking_with_caller(work).await {
                    Ok(Ok(reply)) => reply.into_response(),
                    Ok(Err(resp)) => resp,
                    Err(error) => {
                        ApiError::internal(format!("api worker failed: {error}")).into_response()
                    }
                };
            }

            match render_coalesced(
                CoalescedRenderSpec {
                    cache_key,
                    mem_cache: std::sync::Arc::clone(&state.psd_thumb_cache),
                    flight: std::sync::Arc::clone(&state.psd_thumb_flight),
                    disk_cache: state.disk_render_cache.clone(),
                    semaphore: std::sync::Arc::clone(&state.psd_render),
                    acquire_timeout: PSD_RENDER_ACQUIRE_TIMEOUT,
                    busy_message: "PSD thumbnail renderer is busy; retry shortly",
                    busy_retry_after: "2",
                    closed_message: "psd render semaphore closed",
                },
                render_psd,
            )
            .await
            {
                Ok(rendered) => ThumbnailReply::BodyShared {
                    mime: rendered.mime,
                    etag,
                    active: false,
                    protected: false,
                    bytes: rendered.bytes,
                }
                .into_response(),
                Err(err) => render_failure_response(err),
            }
        }
        Ok(Ok(ThumbnailPlan::RenderFont {
            item_id,
            path,
            etag,
            cache_key,
            protected,
        })) => {
            let render_font = move || -> Result<
                crate::render_cache::CachedRender,
                crate::render_cache::RenderFailure,
            > {
                let decoded = phoenix_media::font::render_font_specimen_file(
                    &path,
                    FONT_THUMB_MAX_EDGE,
                    None,
                )
                .ok_or_else(|| {
                    crate::render_cache::RenderFailure::NotFound(
                        "font specimen preview unavailable".into(),
                    )
                })?;
                let (mime, bytes) = phoenix_media::decode::encode_thumbnail_webp_or_png(&decoded)
                    .map_err(|err| {
                        crate::render_cache::RenderFailure::Internal(format!(
                            "encode font specimen thumbnail: {err}"
                        ))
                    })?;
                Ok(crate::render_cache::CachedRender {
                    mime,
                    bytes: std::sync::Arc::from(bytes),
                })
            };

            if protected {
                let permit = match tokio::time::timeout(
                    FONT_RENDER_ACQUIRE_TIMEOUT,
                    state.font_render.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        return ApiError::internal("font render semaphore closed").into_response();
                    }
                    Err(_) => {
                        return service_unavailable_retry_after(
                            "Font specimen renderer is busy; retry shortly",
                            "2",
                        );
                    }
                };
                let render_state = state.clone();
                let work = move || -> Result<ThumbnailReply, Response> {
                    let _permit = permit;
                    let session_id = current_session_id();
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    let rendered = render_font().map_err(render_failure_response)?;
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    Ok(ThumbnailReply::BodyShared {
                        mime: rendered.mime,
                        etag,
                        active: false,
                        protected: true,
                        bytes: rendered.bytes,
                    })
                };
                return match spawn_blocking_with_caller(work).await {
                    Ok(Ok(reply)) => reply.into_response(),
                    Ok(Err(resp)) => resp,
                    Err(error) => {
                        ApiError::internal(format!("api worker failed: {error}")).into_response()
                    }
                };
            }

            match render_coalesced(
                CoalescedRenderSpec {
                    cache_key,
                    mem_cache: std::sync::Arc::clone(&state.font_thumb_cache),
                    flight: std::sync::Arc::clone(&state.font_thumb_flight),
                    disk_cache: state.disk_render_cache.clone(),
                    semaphore: std::sync::Arc::clone(&state.font_render),
                    acquire_timeout: FONT_RENDER_ACQUIRE_TIMEOUT,
                    busy_message: "Font specimen renderer is busy; retry shortly",
                    busy_retry_after: "2",
                    closed_message: "font render semaphore closed",
                },
                render_font,
            )
            .await
            {
                Ok(rendered) => ThumbnailReply::BodyShared {
                    mime: rendered.mime,
                    etag,
                    active: false,
                    protected: false,
                    bytes: rendered.bytes,
                }
                .into_response(),
                Err(err) => render_failure_response(err),
            }
        }
        Ok(Ok(ThumbnailPlan::RenderRaw {
            item_id,
            path,
            etag,
            cache_key,
            protected,
        })) => {
            let render_raw = move || -> Result<
                crate::render_cache::CachedRender,
                crate::render_cache::RenderFailure,
            > {
                let decoded = phoenix_media::raw::decode_raw_file(&path, RAW_THUMB_MAX_EDGE)
                    .ok_or_else(|| {
                        crate::render_cache::RenderFailure::NotFound(
                            "Camera RAW thumbnail preview unavailable".into(),
                        )
                    })?;
                let (mime, bytes) = phoenix_media::decode::encode_thumbnail_compact(
                    &decoded,
                    RAW_THUMB_JPEG_QUALITY,
                )
                .map_err(|err| {
                    crate::render_cache::RenderFailure::Internal(format!(
                        "encode camera raw thumbnail: {err}"
                    ))
                })?;
                Ok(crate::render_cache::CachedRender {
                    mime,
                    bytes: std::sync::Arc::from(bytes),
                })
            };

            if protected {
                let permit = match tokio::time::timeout(
                    RAW_RENDER_ACQUIRE_TIMEOUT,
                    state.raw_render.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        return ApiError::internal("raw render semaphore closed").into_response();
                    }
                    Err(_) => {
                        return service_unavailable_retry_after(
                            "Camera RAW thumbnail renderer is busy; retry shortly",
                            "2",
                        );
                    }
                };
                let render_state = state.clone();
                let work = move || -> Result<ThumbnailReply, Response> {
                    let _permit = permit;
                    let session_id = current_session_id();
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    let rendered = render_raw().map_err(render_failure_response)?;
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    Ok(ThumbnailReply::BodyShared {
                        mime: rendered.mime,
                        etag,
                        active: false,
                        protected: true,
                        bytes: rendered.bytes,
                    })
                };
                return match spawn_blocking_with_caller(work).await {
                    Ok(Ok(reply)) => reply.into_response(),
                    Ok(Err(resp)) => resp,
                    Err(error) => {
                        ApiError::internal(format!("api worker failed: {error}")).into_response()
                    }
                };
            }

            match render_coalesced(
                CoalescedRenderSpec {
                    cache_key,
                    mem_cache: std::sync::Arc::clone(&state.raw_thumb_cache),
                    flight: std::sync::Arc::clone(&state.raw_thumb_flight),
                    disk_cache: state.disk_render_cache.clone(),
                    semaphore: std::sync::Arc::clone(&state.raw_render),
                    acquire_timeout: RAW_RENDER_ACQUIRE_TIMEOUT,
                    busy_message: "Camera RAW thumbnail renderer is busy; retry shortly",
                    busy_retry_after: "2",
                    closed_message: "raw render semaphore closed",
                },
                render_raw,
            )
            .await
            {
                Ok(rendered) => ThumbnailReply::BodyShared {
                    mime: rendered.mime,
                    etag,
                    active: false,
                    protected: false,
                    bytes: rendered.bytes,
                }
                .into_response(),
                Err(err) => render_failure_response(err),
            }
        }
        Ok(Ok(ThumbnailPlan::RenderModel3d {
            item_id,
            path,
            etag,
            cache_key,
            protected,
        })) => {
            let render_model3d = move || -> Result<
                crate::render_cache::CachedRender,
                crate::render_cache::RenderFailure,
            > {
                let decoded = phoenix_media::model3d::render_model_preview_image_file(
                    &path,
                    MODEL3D_THUMB_MAX_EDGE,
                )
                .ok_or_else(|| {
                    crate::render_cache::RenderFailure::NotFound(
                        "3D model thumbnail preview unavailable".into(),
                    )
                })?;
                let (mime, bytes) = phoenix_media::decode::encode_thumbnail_webp_or_png(&decoded)
                    .map_err(|err| {
                        crate::render_cache::RenderFailure::Internal(format!(
                            "encode 3d model thumbnail: {err}"
                        ))
                    })?;
                Ok(crate::render_cache::CachedRender {
                    mime,
                    bytes: std::sync::Arc::from(bytes),
                })
            };

            if protected {
                let permit = match tokio::time::timeout(
                    MODEL3D_RENDER_ACQUIRE_TIMEOUT,
                    state.model3d_render.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        return ApiError::internal("3d model render semaphore closed")
                            .into_response();
                    }
                    Err(_) => {
                        return service_unavailable_retry_after(
                            "3D model thumbnail renderer is busy; retry shortly",
                            "2",
                        );
                    }
                };
                let render_state = state.clone();
                let work = move || -> Result<ThumbnailReply, Response> {
                    let _permit = permit;
                    let session_id = current_session_id();
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    let rendered = render_model3d().map_err(render_failure_response)?;
                    {
                        let db = read_db(&render_state).map_err(IntoResponse::into_response)?;
                        ensure_item_unlocked(&render_state, &db, session_id, item_id)
                            .map_err(IntoResponse::into_response)?;
                    }
                    Ok(ThumbnailReply::BodyShared {
                        mime: rendered.mime,
                        etag,
                        active: false,
                        protected: true,
                        bytes: rendered.bytes,
                    })
                };
                return match spawn_blocking_with_caller(work).await {
                    Ok(Ok(reply)) => reply.into_response(),
                    Ok(Err(resp)) => resp,
                    Err(error) => {
                        ApiError::internal(format!("api worker failed: {error}")).into_response()
                    }
                };
            }

            match render_coalesced(
                CoalescedRenderSpec {
                    cache_key,
                    mem_cache: std::sync::Arc::clone(&state.model3d_thumb_cache),
                    flight: std::sync::Arc::clone(&state.model3d_thumb_flight),
                    disk_cache: state.disk_render_cache.clone(),
                    semaphore: std::sync::Arc::clone(&state.model3d_render),
                    acquire_timeout: MODEL3D_RENDER_ACQUIRE_TIMEOUT,
                    busy_message: "3D model thumbnail renderer is busy; retry shortly",
                    busy_retry_after: "2",
                    closed_message: "3d model render semaphore closed",
                },
                render_model3d,
            )
            .await
            {
                Ok(rendered) => ThumbnailReply::BodyShared {
                    mime: rendered.mime,
                    etag,
                    active: false,
                    protected: false,
                    bytes: rendered.bytes,
                }
                .into_response(),
                Err(err) => render_failure_response(err),
            }
        }
        Ok(Err(error)) => error.into_response(),
        Err(error) => ApiError::internal(format!("api worker failed: {error}")).into_response(),
    }
}

enum ThumbnailPlan {
    Ready(ThumbnailReply),
    RenderSvg {
        item_id: ItemId,
        path: PathBuf,
        etag: String,
        cache_key: String,
        protected: bool,
    },
    RenderPsd {
        item_id: ItemId,
        path: PathBuf,
        etag: String,
        cache_key: String,
        protected: bool,
    },
    RenderFont {
        item_id: ItemId,
        path: PathBuf,
        etag: String,
        cache_key: String,
        protected: bool,
    },
    RenderRaw {
        item_id: ItemId,
        path: PathBuf,
        etag: String,
        cache_key: String,
        protected: bool,
    },
    RenderModel3d {
        item_id: ItemId,
        path: PathBuf,
        etag: String,
        cache_key: String,
        protected: bool,
    },
}

/// What the thumbnail endpoint sends back.
#[derive(Debug)]
pub(crate) enum ThumbnailReply {
    Body {
        mime: &'static str,
        etag: String,
        active: bool,
        protected: bool,
        bytes: axum::body::Bytes,
    },
    BodyShared {
        mime: &'static str,
        etag: String,
        active: bool,
        protected: bool,
        bytes: std::sync::Arc<[u8]>,
    },
    NotModified {
        etag: String,
        active: bool,
        protected: bool,
    },
}

impl IntoResponse for ThumbnailReply {
    fn into_response(self) -> Response {
        let (mut response, etag, active, protected) = match self {
            ThumbnailReply::Body {
                mime,
                etag,
                active,
                protected,
                bytes,
            } => {
                let mut response = (StatusCode::OK, bytes).into_response();
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
                (response, etag, active, protected)
            }
            ThumbnailReply::BodyShared {
                mime,
                etag,
                active,
                protected,
                bytes,
            } => {
                let mut response =
                    (StatusCode::OK, axum::body::Bytes::from_owner(bytes)).into_response();
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
                (response, etag, active, protected)
            }
            ThumbnailReply::NotModified {
                etag,
                active,
                protected,
            } => (
                StatusCode::NOT_MODIFIED.into_response(),
                etag,
                active,
                protected,
            ),
        };
        let headers = response.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&etag) {
            headers.insert(header::ETAG, value);
        }
        let cache_control = if protected {
            "no-store"
        } else {
            "private, max-age=3600"
        };
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        crate::original::harden(headers, active);
        response
    }
}

/// Canonical roots of the item directories, cached per raw path for [`ROOT_TTL`] so a burst of
/// grid thumbnail requests does not re-resolve `<uploads>` and `<library>/images` every time.
///
/// The TTL bounds how long a re-pointed root (a symlinked root or ancestor that now targets
/// another directory while the old one still exists) keeps resolving to its old target. A failed
/// canonicalize is never cached (`uploads/` may not exist before the first upload), and a vanished
/// root or a containment miss re-resolves at once, so a moved root fails closed.
#[derive(Debug, Default)]
pub struct MediaRoots {
    uploads: RootSlot,
    library: RootSlot,
}

/// How long a resolved root is trusted before it is canonicalized again.
const ROOT_TTL: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug)]
struct CachedRoot {
    base: PathBuf,
    root: PathBuf,
    expires_at: std::time::Instant,
}

#[derive(Debug, Default)]
struct RootSlot(std::sync::RwLock<Option<CachedRoot>>);

impl RootSlot {
    fn canonical(&self, base: &FsPath, refresh: bool) -> Option<PathBuf> {
        if !refresh
            && let Ok(cached) = self.0.read()
            && let Some(entry) = cached.as_ref()
            && entry.base == base
            && std::time::Instant::now() < entry.expires_at
        {
            return Some(entry.root.clone());
        }
        let root = base.canonicalize().ok();
        match &root {
            Some(resolved) => {
                if let Ok(mut cached) = self.0.write() {
                    *cached = Some(CachedRoot {
                        base: base.to_path_buf(),
                        root: resolved.clone(),
                        expires_at: std::time::Instant::now() + ROOT_TTL,
                    });
                }
            }
            // Drop a stale entry, but skip the exclusive lock when there is nothing to clear
            // (the common "no uploads yet" case on every request).
            None => {
                if self.0.read().is_ok_and(|cached| cached.is_some())
                    && let Ok(mut cached) = self.0.write()
                {
                    *cached = None;
                }
            }
        }
        root
    }

    /// Makes the cached root due for re-resolution, as if [`ROOT_TTL`] had passed.
    #[cfg(all(test, unix))]
    fn expire(&self) {
        if let Ok(mut cached) = self.0.write()
            && let Some(entry) = cached.as_mut()
        {
            entry.expires_at = std::time::Instant::now();
        }
    }

    /// `<canonical base>/<child>`, canonicalized, if it exists and stays inside the base.
    fn contained(&self, base: &FsPath, child: &str) -> Option<PathBuf> {
        let root = self.canonical(base, false)?;
        match root.join(child).canonicalize() {
            Ok(dir) if dir.starts_with(&root) => return Some(dir),
            // Containment miss: re-resolve the root before giving up.
            Ok(_) => {}
            // The item directory is simply absent under a root that still exists.
            Err(_) if root.is_dir() => return None,
            // The cached root itself vanished (moved or re-pointed): re-resolve it.
            Err(_) => {}
        }
        let root = self.canonical(base, true)?;
        let dir = root.join(child).canonicalize().ok()?;
        dir.starts_with(&root).then_some(dir)
    }
}

/// Directories that may hold an item's files: the upload dir first, then the adopted library
/// (read-only).
pub fn item_info_dirs(state: &DaemonState, item: &Item) -> Result<Vec<PathBuf>, ApiError> {
    let library_root = {
        let db = read_db(state)?;
        read_library_root(&db)?
    };
    item_dirs(state, &item.eagle_id.0, library_root.as_deref())
}

/// [`item_info_dirs`] for a caller that already read `library_root` (no database access).
pub(crate) fn item_dirs(
    state: &DaemonState,
    eagle_id: &str,
    library_root: Option<&str>,
) -> Result<Vec<PathBuf>, ApiError> {
    // The id comes from imported directory names, so it is untrusted path input.
    if !is_plain_file_name(eagle_id) {
        return Err(ApiError::forbidden("item id is not a safe directory name"));
    }
    let child = format!("{eagle_id}.info");
    let roots = &state.media_roots;
    let mut dirs = Vec::new();
    if let Some(data_dir) = state.uploads_parent()
        && let Some(dir) = roots.uploads.contained(&data_dir.join("uploads"), &child)
    {
        dirs.push(dir);
    }
    if let Some(root) = library_root
        && let Some(dir) = roots
            .library
            .contained(&FsPath::new(root).join("images"), &child)
    {
        dirs.push(dir);
    }
    Ok(dirs)
}

/// A single path component that cannot traverse: non-empty, no separators, no NUL, not `.`/`..`,
/// and exactly one normal component (so a Windows drive-relative `C:foo` is rejected too).
pub(crate) use phoenix_core::atomic_fs::is_plain_file_name;

/// Shared implementation for [`lookup_media_with_protection`] and [`lookup_media`].
///
/// Consolidates folder-lock validation and protection detection into a single
/// `folder_lock_snapshot` (at most one `PRAGMA data_version` check) and at most one primary-key
/// lookup on `item_folders(item_id, folder_id)`:
/// - When the library has zero password-protected folders, skips `item_folders` completely.
/// - When `need_protection == false` and every directly protected folder is already validly
///   unlocked for `session_id`, skips `item_folders` completely.
/// - Otherwise inspects the item's folder rows once against `snap.protected_chains` and the
///   session's valid unlocked set, returning uniform `404` if ANY folder membership is locked so
///   locked item IDs are indistinguishable from absent IDs.
fn lookup_media_inner(
    state: &DaemonState,
    raw: &str,
    need_protection: bool,
) -> Result<(ItemMedia, Vec<PathBuf>, bool), ApiError> {
    let session_id = current_session_id();
    let (found, protected) = {
        let db = read_db(state)?;
        let found = db
            .lookup_item_media(raw, LIBRARY_ROOT_META_KEY)
            .map_err(storage)?
            .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
        let snap = state.folder_lock_snapshot(&db).map_err(storage)?;
        let protected = if snap.all_protected_ids.is_empty() {
            if session_id.is_some()
                && state
                    .unlocked_sessions
                    .read()
                    .is_ok_and(|guard| !guard.is_empty())
            {
                let _ = state.unlocked_folders_for_session(session_id, &snap.verifier_fingerprints);
            }
            false
        } else {
            let unlocked =
                state.unlocked_folders_for_session(session_id, &snap.verifier_fingerprints);
            let all_unlocked_for_session = !unlocked.is_empty()
                && snap
                    .direct_protected
                    .iter()
                    .all(|fid| unlocked.contains(fid));
            if !need_protection && all_unlocked_for_session {
                false
            } else {
                let mut stmt = db
                    .conn()
                    .prepare_cached("SELECT folder_id FROM item_folders WHERE item_id = ?1")
                    .map_err(sql_err("prepare item folder lock check"))?;
                let rows = stmt
                    .query_map([i64::from(found.media.id.0)], |row| {
                        row.get::<_, i64>(0).map(|v| FolderId(v as u32))
                    })
                    .map_err(sql_err("query item folder lock check"))?;
                let mut is_protected = false;
                for row in rows {
                    let fid = row.map_err(sql_err("read item folder lock check"))?;
                    if let Some(chain) = snap.protected_chains.get(&fid) {
                        if chain.iter().any(|ancestor| !unlocked.contains(ancestor)) {
                            return Err(ApiError::not_found(format!("item {raw} not found")));
                        }
                        is_protected = true;
                    }
                }
                need_protection && is_protected
            }
        };
        (found, protected)
    };
    let dirs = item_dirs(state, &found.media.eagle_id, found.meta_value.as_deref())?;
    Ok((found.media, dirs, protected))
}

/// Resolves an item id to its file-locating columns, item directories, and whether the item
/// belongs to any password-protected folder (even when unlocked in the caller's session).
pub(crate) fn lookup_media_with_protection(
    state: &DaemonState,
    raw: &str,
) -> Result<(ItemMedia, Vec<PathBuf>, bool), ApiError> {
    lookup_media_inner(state, raw, true)
}

/// Resolves an item id to its file-locating columns and the library root in one query, holding
/// a pooled reader only for that statement.
pub(crate) fn lookup_media(
    state: &DaemonState,
    raw: &str,
) -> Result<(ItemMedia, Vec<PathBuf>), ApiError> {
    let (media, dirs, _) = lookup_media_inner(state, raw, false)?;
    Ok((media, dirs))
}

fn item_thumbnail_plan(
    state: &DaemonState,
    params: &HashMap<String, String>,
    if_none_match: &[HeaderValue],
) -> Result<ThumbnailPlan, ApiError> {
    let raw = params
        .get("id")
        .map(String::as_str)
        .ok_or_else(|| ApiError::bad_request("missing id"))?;
    let (item, dirs, protected) = lookup_media_with_protection(state, raw)?;
    if dirs.is_empty() {
        return Err(ApiError::not_found("item thumbnail directory not found"));
    }
    let mut last_error = ApiError::not_found("item has no thumbnail");
    for info_dir in dirs {
        match find_thumbnail_file(&info_dir, &item) {
            Ok(thumbnail) => {
                let thumbnail = thumbnail
                    .canonicalize()
                    .map_err(|_| ApiError::not_found("thumbnail file not found"))?;
                if !thumbnail.starts_with(&info_dir) {
                    return Err(ApiError::forbidden(
                        "thumbnail file escapes the item directory",
                    ));
                }
                let metadata = std::fs::metadata(&thumbnail)
                    .map_err(|error| ApiError::internal(format!("stat thumbnail: {error}")))?;
                let etag = crate::original::file_etag(&metadata);
                let active = crate::original::is_active_path(&thumbnail);
                if !protected
                    && if_none_match
                        .iter()
                        .any(|value| crate::original::etag_matches(value, &etag))
                {
                    return Ok(ThumbnailPlan::Ready(ThumbnailReply::NotModified {
                        etag,
                        active,
                        protected,
                    }));
                }
                let bytes = std::fs::read(&thumbnail)
                    .map_err(|error| ApiError::internal(format!("read thumbnail: {error}")))?;
                let mime = crate::original::sniff_image_mime(&bytes)
                    .unwrap_or_else(|| crate::original::mime_for_path(&thumbnail));
                return Ok(ThumbnailPlan::Ready(ThumbnailReply::Body {
                    mime,
                    etag,
                    active,
                    protected,
                    bytes: axum::body::Bytes::from(bytes),
                }));
            }
            Err(error) => {
                if let Some(orig) = crate::original::find_original(&info_dir, &item)
                    && (phoenix_media::svg::is_svg_path(&orig)
                        || phoenix_media::psd::is_psd_path(&orig)
                        || phoenix_media::raw::is_raw_path(&orig)
                        || phoenix_media::font::is_font_path(&orig)
                        || phoenix_media::model3d::is_model3d_path(&orig))
                {
                    let is_svg = phoenix_media::svg::is_svg_path(&orig);
                    let is_psd = !is_svg && phoenix_media::psd::is_psd_path(&orig);
                    let is_raw = !is_svg && !is_psd && phoenix_media::raw::is_raw_path(&orig);
                    let is_font =
                        !is_svg && !is_psd && !is_raw && phoenix_media::font::is_font_path(&orig);
                    let orig = match orig.canonicalize() {
                        Ok(p) => p,
                        Err(_) => {
                            last_error = ApiError::not_found("thumbnail file not found");
                            continue;
                        }
                    };
                    if !orig.starts_with(&info_dir) {
                        last_error =
                            ApiError::forbidden("thumbnail file escapes the item directory");
                        continue;
                    }
                    let metadata = match std::fs::metadata(&orig) {
                        Ok(meta) => meta,
                        Err(err) => {
                            last_error =
                                ApiError::internal(format!("stat rendered original: {err}"));
                            continue;
                        }
                    };
                    let raw_etag = crate::original::file_etag(&metadata);
                    let etag = if is_svg {
                        format!(
                            "\"{}-svg-webp-v2-{SVG_THUMB_MIN_EDGE}-{SVG_THUMB_MAX_EDGE}\"",
                            raw_etag.trim_matches('"')
                        )
                    } else if is_psd {
                        format!(
                            "\"{}-psd-thumb-v2-{PSD_THUMB_MAX_EDGE}\"",
                            raw_etag.trim_matches('"')
                        )
                    } else if is_raw {
                        format!(
                            "\"{}-raw-thumb-v1-{RAW_THUMB_MAX_EDGE}\"",
                            raw_etag.trim_matches('"')
                        )
                    } else if is_font {
                        format!(
                            "\"{}-font-specimen-v1-{FONT_THUMB_MAX_EDGE}\"",
                            raw_etag.trim_matches('"')
                        )
                    } else {
                        format!(
                            "\"{}-model3d-v1-{MODEL3D_THUMB_MAX_EDGE}\"",
                            raw_etag.trim_matches('"')
                        )
                    };
                    if !protected
                        && if_none_match
                            .iter()
                            .any(|value| crate::original::etag_matches(value, &etag))
                    {
                        return Ok(ThumbnailPlan::Ready(ThumbnailReply::NotModified {
                            etag,
                            active: false,
                            protected,
                        }));
                    }
                    if is_svg {
                        let cache_key = format!("svg|{}|{etag}", orig.display());
                        if !protected
                            && let Some(hit) = state
                                .svg_thumb_cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&cache_key)
                        {
                            return Ok(ThumbnailPlan::Ready(ThumbnailReply::BodyShared {
                                mime: hit.mime,
                                etag,
                                active: false,
                                protected: false,
                                bytes: hit.bytes,
                            }));
                        }
                        return Ok(ThumbnailPlan::RenderSvg {
                            item_id: item.id,
                            path: orig,
                            etag,
                            cache_key,
                            protected,
                        });
                    } else if is_psd {
                        let cache_key = format!("psd|{}|{etag}", orig.display());
                        if !protected
                            && let Some(hit) = state
                                .psd_thumb_cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&cache_key)
                        {
                            return Ok(ThumbnailPlan::Ready(ThumbnailReply::BodyShared {
                                mime: hit.mime,
                                etag,
                                active: false,
                                protected: false,
                                bytes: hit.bytes,
                            }));
                        }
                        return Ok(ThumbnailPlan::RenderPsd {
                            item_id: item.id,
                            path: orig,
                            etag,
                            cache_key,
                            protected,
                        });
                    } else if is_raw {
                        let cache_key = format!("raw|{}|{etag}", orig.display());
                        if !protected
                            && let Some(hit) = state
                                .raw_thumb_cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&cache_key)
                        {
                            return Ok(ThumbnailPlan::Ready(ThumbnailReply::BodyShared {
                                mime: hit.mime,
                                etag,
                                active: false,
                                protected: false,
                                bytes: hit.bytes,
                            }));
                        }
                        return Ok(ThumbnailPlan::RenderRaw {
                            item_id: item.id,
                            path: orig,
                            etag,
                            cache_key,
                            protected,
                        });
                    } else if is_font {
                        let cache_key = format!("font|{}|{etag}", orig.display());
                        if !protected
                            && let Some(hit) = state
                                .font_thumb_cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&cache_key)
                        {
                            return Ok(ThumbnailPlan::Ready(ThumbnailReply::BodyShared {
                                mime: hit.mime,
                                etag,
                                active: false,
                                protected: false,
                                bytes: hit.bytes,
                            }));
                        }
                        return Ok(ThumbnailPlan::RenderFont {
                            item_id: item.id,
                            path: orig,
                            etag,
                            cache_key,
                            protected,
                        });
                    } else {
                        let cache_key = format!("model3d|{}|{etag}", orig.display());
                        if !protected
                            && let Some(hit) = state
                                .model3d_thumb_cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&cache_key)
                        {
                            return Ok(ThumbnailPlan::Ready(ThumbnailReply::BodyShared {
                                mime: hit.mime,
                                etag,
                                active: false,
                                protected: false,
                                bytes: hit.bytes,
                            }));
                        }
                        return Ok(ThumbnailPlan::RenderModel3d {
                            item_id: item.id,
                            path: orig,
                            etag,
                            cache_key,
                            protected,
                        });
                    }
                }
                last_error = error;
            }
        }
    }
    Err(last_error)
}

/// Sidecar extensions probed directly, most common first.
const SIDECAR_EXTS: [&str; 6] = ["png", "webp", "jpg", "jpeg", "gif", "avif"];

/// Picks the sidecar thumbnail (`{name}_thumbnail.*` / `_thumbnail.png`) first, falling back
/// to an image original only (never streaming raw video files as thumbnails).
///
/// The usual Eagle layout is answered by a few direct `stat`s ([`probe_thumbnail_file`]); only
/// when those miss does it list and resolve the whole directory.
pub(crate) fn find_thumbnail_file(
    info_dir: &FsPath,
    item: &ItemMedia,
) -> Result<PathBuf, ApiError> {
    match probe_thumbnail_file(info_dir, item) {
        Some(found) => Ok(found),
        None => scan_thumbnail_file(info_dir, item),
    }
}

/// Direct probe, without listing the directory: `{name}_thumbnail.{png,webp,…}`, taken only when
/// the exact original `{name}.{ext}` is also present. That is the layout Eagle writes, and there
/// the scan resolves the same sidecar. Any other layout (no named sidecar, a sidecar with another
/// extension or case, a renamed original) is left to the scan, so the probe never chooses a
/// different file than the scan would.
///
/// `name`/`ext` are untrusted imported metadata, so the probe only runs when they form a single
/// plain file name; anything else goes straight to the scan.
fn probe_thumbnail_file(info_dir: &FsPath, item: &ItemMedia) -> Option<PathBuf> {
    let original_name = if item.ext.is_empty() {
        item.name.clone()
    } else {
        format!("{}.{}", item.name, item.ext)
    };
    if !is_plain_file_name(&item.name)
        || !is_plain_file_name(&original_name)
        || original_name == "metadata.json"
    {
        return None;
    }
    let sidecar = SIDECAR_EXTS
        .iter()
        .map(|ext| info_dir.join(format!("{}_thumbnail.{ext}", item.name)))
        .find(|sidecar| sidecar.is_file())?;
    info_dir.join(&original_name).is_file().then_some(sidecar)
}

/// Probes fallback custom-thumbnail sidecars written when `item.name` is unsafe or ends with
/// `_thumbnail` (`{eagle_id}_thumbnail.{ext}` and `{eagle_id}_custom_thumbnail.{ext}`).
fn fallback_custom_thumb(info_dir: &FsPath, eagle_id: &str) -> Option<PathBuf> {
    if !is_plain_file_name(eagle_id) {
        return None;
    }
    for prefix in [eagle_id.to_string(), format!("{eagle_id}_custom")] {
        for ext in SIDECAR_EXTS {
            let sidecar = info_dir.join(format!("{prefix}_thumbnail.{ext}"));
            if sidecar.is_file() {
                return Some(sidecar);
            }
        }
    }
    None
}

/// The full directory-scanning resolution used when the direct probe finds nothing.
fn scan_thumbnail_file(info_dir: &FsPath, item: &ItemMedia) -> Result<PathBuf, ApiError> {
    if let Ok(resolved) =
        phoenix_eagle::scanner::resolve_info_dir(info_dir, Some(&item.name), Some(&item.ext))
    {
        if let Some(thumb) = resolved.thumbnail_path {
            return Ok(thumb);
        }
        if let Some(custom) = fallback_custom_thumb(info_dir, &item.eagle_id) {
            return Ok(custom);
        }
        let literal = info_dir.join("_thumbnail.png");
        if literal.is_file() {
            return Ok(literal);
        }
        if item.kind != MediaKind::Video
            && let Some(asset) = resolved.asset_path
            && is_thumbnail_image_path(&asset)
        {
            return Ok(asset);
        }
    }
    if is_plain_file_name(&item.name) {
        for ext in SIDECAR_EXTS {
            let sidecar = info_dir.join(format!("{}_thumbnail.{ext}", item.name));
            if sidecar.is_file() {
                return Ok(sidecar);
            }
        }
    }
    if let Some(custom) = fallback_custom_thumb(info_dir, &item.eagle_id) {
        return Ok(custom);
    }
    let literal = info_dir.join("_thumbnail.png");
    if literal.is_file() {
        return Ok(literal);
    }
    let original_name = if item.ext.is_empty() {
        item.name.clone()
    } else {
        format!("{}.{}", item.name, item.ext)
    };
    if item.kind != MediaKind::Video && is_plain_file_name(&original_name) {
        let original = info_dir.join(&original_name);
        if original.is_file() && is_thumbnail_image_path(&original) {
            return Ok(original);
        }
    }
    let entries = std::fs::read_dir(info_dir)
        .map_err(|error| ApiError::internal(format!("read item directory: {error}")))?;
    let mut fallback_image: Option<PathBuf> = None;
    for entry in entries {
        let entry =
            entry.map_err(|error| ApiError::internal(format!("read item entry: {error}")))?;
        let path = entry.path();
        let file_name = entry.file_name();
        let file_name_str = file_name.to_string_lossy();
        if !path.is_file() || file_name_str == "metadata.json" {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if stem.ends_with("_thumbnail")
            && !file_name_str.eq_ignore_ascii_case(&original_name)
            && is_thumbnail_image_path(&path)
        {
            return Ok(path);
        }
        if item.kind != MediaKind::Video
            && fallback_image.is_none()
            && is_thumbnail_image_path(&path)
        {
            fallback_image = Some(path);
        }
    }
    fallback_image.ok_or_else(|| ApiError::not_found("item has no thumbnail"))
}

fn is_thumbnail_image_path(path: &FsPath) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "avif" | "ico")
    )
}

// ---------------------------------------------------------------------------------------------
// Upload
// ---------------------------------------------------------------------------------------------

/// A probe that only knows the upright size (no palette, no thumbnail).
fn dimensions_only(width: u32, height: u32) -> MediaProbe {
    MediaProbe {
        width,
        height,
        ..MediaProbe::default()
    }
}

fn ext_for_mime(mime: &str) -> Option<&'static str> {
    Some(
        match mime.split(';').next()?.trim().to_ascii_lowercase().as_str() {
            "image/jpeg" | "image/jpg" => "jpg",
            "image/png" => "png",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "image/avif" => "avif",
            "image/heic" => "heic",
            "image/bmp" => "bmp",
            "image/tiff" => "tiff",
            "image/svg+xml" => "svg",
            "image/x-adobe-dng" => "dng",
            "image/x-canon-cr2" => "cr2",
            "image/x-canon-cr3" => "cr3",
            "image/x-nikon-nef" => "nef",
            "image/x-sony-arw" => "arw",
            "image/x-olympus-orf" => "orf",
            "image/x-panasonic-rw2" => "rw2",
            "image/x-pentax-pef" => "pef",
            "image/x-fuji-raf" => "raf",
            "image/x-samsung-srw" => "srw",
            "video/mp4" => "mp4",
            "video/quicktime" => "mov",
            "video/webm" => "webm",
            "video/x-matroska" => "mkv",
            "application/pdf" => "pdf",
            "font/ttf" | "application/x-font-ttf" | "application/font-sfnt" => "ttf",
            "font/otf" | "application/x-font-otf" => "otf",
            "font/woff" | "application/font-woff" => "woff",
            "font/woff2" | "application/font-woff2" => "woff2",
            "font/collection" => "ttc",
            _ => return None,
        },
    )
}

/// Random 13-character item id in Eagle's format (base-36 time + five random characters). A
/// collision is caught by the `UNIQUE(eagle_id)` constraint on insert.
fn new_eagle_id() -> Result<String, ApiError> {
    let mut bytes = [0u8; 5];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| ApiError::internal(format!("CSPRNG failed: {error}")))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
    Ok(phoenix_core::eagle_style_id(now, &bytes))
}

/// `POST /api/item/upload` — JSON `{ filename, mimeType?, folderId?, tags?, annotation?, url?,
/// dataBase64 }`. `url` is the page the file came from, stored as the item's source. The route
/// body limit is [`MAX_UPLOAD_BODY_BYTES`].
pub async fn item_upload(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || item_upload_impl(&state, &body)).await
}

fn item_upload_impl(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let encoded = body
        .get("dataBase64")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("dataBase64 is required"))?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|error| {
            ApiError::bad_request(format!("dataBase64 is not valid base64: {error}"))
        })?;
    if data.is_empty() {
        return Err(ApiError::bad_request("upload is empty"));
    }
    persist_upload(state, body, &data, None, CaptureMeta::default())
}

#[path = "resume.rs"]
mod resume;

#[path = "capture.rs"]
pub(crate) mod capture;

/// Item fields only the Eagle-compatible capture routes set (see [`capture`]).
#[derive(Debug, Default)]
pub(crate) struct CaptureMeta {
    /// Eagle `star`, `0..=5`.
    pub rating: Option<u8>,
    /// Eagle `modificationTime`: the creation time the item sorts by.
    pub created_at_ms: Option<i64>,
    /// A preview image (a bookmark's `base64` thumbnail) used when the file itself has none.
    pub preview: Option<Vec<u8>>,
    /// When set (e.g. "Save edited copy"), re-verify lock state under the writer lock and inherit
    /// all of this source item's folders so vault photos never get saved publicly outside the vault.
    pub inherit_folders_from: Option<ItemId>,
}

const STREAM_LIMIT: u64 = 8 * 1024 * 1024 * 1024;
static STREAMS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

const UPLOAD_IDLE: std::time::Duration = std::time::Duration::from_secs(60);
static RESERVED: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
struct Reservation(u64);

impl Reservation {
    fn acquire(dir: &FsPath, bytes: u64) -> Result<Self, ApiError> {
        let mut reserved = RESERVED.lock().unwrap_or_else(|err| err.into_inner());
        let free = fs2::available_space(dir).map_err(storage_error)?;
        check_capacity(bytes, free.saturating_sub(*reserved))?;
        *reserved += bytes;
        Ok(Self(bytes))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        *RESERVED.lock().unwrap_or_else(|err| err.into_inner()) -= self.0;
    }
}

async fn next_chunk<S: futures_util::Stream + Unpin>(
    chunks: &mut S,
    idle: std::time::Duration,
) -> Result<Option<S::Item>, ApiError> {
    use futures_util::StreamExt;
    tokio::time::timeout(idle, chunks.next())
        .await
        .map_err(|_| ApiError::new(StatusCode::REQUEST_TIMEOUT, "Upload stalled"))
}

fn storage_error(err: std::io::Error) -> ApiError {
    if err.kind() == std::io::ErrorKind::StorageFull {
        ApiError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "Not enough space on the library disk",
        )
    } else {
        ApiError::internal(format!("cannot store upload: {err}"))
    }
}

fn check_capacity(length: u64, available: u64) -> Result<(), ApiError> {
    if length > STREAM_LIMIT {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file exceeds 8 GiB",
        ));
    }
    // Reserve room for a thumbnail and database writes.
    if available < length.saturating_add(8 * 1024 * 1024) {
        return Err(ApiError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "Not enough space on the library disk",
        ));
    }
    Ok(())
}

/// Called before opening the listener, while holding the exclusive data-directory lock.
/// Only this daemon's interrupted stream files are eligible.
pub fn discard_interrupted_streams(data_dir: &FsPath) {
    let staging = data_dir.join("staging");
    if phoenix_db::layout::require_plain(data_dir).is_err()
        || phoenix_db::layout::require_plain(&staging).is_err()
    {
        return;
    }
    resume::sweep(&staging);
    let Ok(entries) = staging.read_dir() else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("suzaku-")
            && name.ends_with(".partial")
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(crate) fn upload_root_with_library(
    state: &DaemonState,
) -> Result<(PathBuf, Option<PathBuf>), ApiError> {
    let data = state
        .uploads_parent()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "uploads are not configured",
            )
        })?
        .canonicalize()
        .map_err(storage_error)?;
    let db = read_db(state)?;
    let library = read_library_root(&db)?.map(PathBuf::from);
    drop(db);
    if !phoenix_db::layout::uploads_allowed(&data.join("uploads"), library.as_deref())
        || phoenix_db::layout::require_plain(&data.join("uploads")).is_err()
        || phoenix_db::layout::require_plain(&data.join("staging")).is_err()
    {
        return Err(ApiError::forbidden(
            "uploads disabled for this data directory",
        ));
    }
    Ok((data, library))
}

pub(crate) fn upload_root(state: &DaemonState) -> Result<PathBuf, ApiError> {
    Ok(upload_root_with_library(state)?.0)
}

/// Stream a raw file without buffering it in the HTTP layer. The temporary file is removed
/// on disconnect, validation failure, duplicate and success. This is a protected write route.
/// Query parameters: `filename`, `mimeType?`, `folderId?` and `url?` (the source page).
pub async fn item_stream(
    State(state): State<DaemonState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    use tokio::io::AsyncWriteExt;
    require_writable(&state)?;
    let dimension = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()?
            .parse::<u32>()
            .ok()
            .filter(|d| (1..=250_000).contains(d))
    };
    if params
        .get("filename")
        .and_then(|s| sanitize_filename(s))
        .is_none()
    {
        return Err(ApiError::bad_request("filename is required"));
    }
    let permit = STREAMS.try_acquire().map_err(|_| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Two uploads are already active",
        )
    })?;
    // HTTP/1.1: a body is empty unless it declares a length or a transfer coding. Only the
    // latter (a chunked stream of unknown size) is refused below.
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .or_else(|| (!headers.contains_key(header::TRANSFER_ENCODING)).then_some(0));
    let target = state.clone();
    let range = resume::Range::parse(&headers, length)?;
    if range.is_none() && length.is_none() {
        // Without a length the disk reservation below would be zero, and a chunked body could
        // fill the library's volume (SQLITE_FULL for every other writer).
        return Err(ApiError::new(
            StatusCode::LENGTH_REQUIRED,
            "Content-Length is required",
        ));
    }
    let expected_hash = match headers.get("x-suzaku-blake3") {
        None => None,
        Some(value) => Some(
            value
                .to_str()
                .ok()
                .map(str::trim)
                .filter(|hex| hex.len() == 64 && hex.bytes().all(|c| c.is_ascii_hexdigit()))
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| ApiError::bad_request("Invalid X-Suzaku-Blake3"))?,
        ),
    };
    let backup_id = headers
        .get("x-suzaku-backup-library")
        .map(|v| {
            v.to_str()
                .map(str::to_owned)
                .map_err(|_| ApiError::bad_request("Invalid backup library"))
        })
        .transpose()?;
    let stream_tags: Vec<String> = match params.get("tags") {
        None => Vec::new(),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else if trimmed.starts_with('[') {
                serde_json::from_str::<Vec<String>>(trimmed)
                    .map_err(|_| ApiError::bad_request("tags must be a JSON array of strings"))?
                    .into_iter()
                    .map(|tag| tag.trim().to_string())
                    .filter(|tag| !tag.is_empty())
                    .collect()
            } else {
                trimmed
                    .split(',')
                    .map(|tag| tag.trim().to_string())
                    .filter(|tag| !tag.is_empty())
                    .collect()
            }
        }
    };
    let metadata = json!({"displayWidth":dimension("x-suzaku-width"),"displayHeight":dimension("x-suzaku-height"),"filename": params.get("filename"), "mimeType":params.get("mimeType"), "folderId":params.get("folderId"), "url":params.get("url"), "tags": stream_tags, "backupLibraryId": backup_id, "expectedBlake3": expected_hash});
    let (stage, range) = tokio::task::spawn_blocking(move || {
        if let Some(id) = backup_id {
            verify_backup_library(&*read_db(&target)?, Some(&id))?;
        }
        let dir = upload_root(&target)?.join("staging");
        std::fs::create_dir_all(&dir).map_err(storage_error)?;
        if let Some(part) = &range {
            resume::sweep(&dir);
            return Ok((part.open(&dir)?, range));
        }
        let reservation = Reservation::acquire(&dir, length.unwrap_or_default())?;
        tempfile::Builder::new()
            .prefix("suzaku-")
            .suffix(".partial")
            .tempfile_in(dir)
            .map(|temp| {
                let (file, path) = temp.into_parts();
                (resume::Stage::Write(file, path, reservation, 0, true), None)
            })
            .map_err(storage_error)
    })
    .await
    .map_err(|_| ApiError::internal("upload worker interrupted"))??;
    let (file, mut path, _reservation, offset, last) = match stage {
        resume::Stage::Probe(offset) => {
            return Ok(success(json!({"offset":offset})).into_response());
        }
        resume::Stage::Write(f, p, r, n, last) => (f, p, r, n, last),
    };
    path.disable_cleanup(range.is_some());
    let mut out = tokio::fs::File::from_std(file);
    let mut chunks = body.into_data_stream();
    let mut size = 0u64;
    while let Some(chunk) = next_chunk(&mut chunks, UPLOAD_IDLE).await? {
        let chunk = chunk.map_err(|_| ApiError::bad_request("interrupted upload"))?;
        size += chunk.len() as u64;
        if size > STREAM_LIMIT || length.is_some_and(|n| size > n) {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "file exceeds 8 GiB",
            ));
        }
        out.write_all(&chunk).await.map_err(storage_error)?;
    }
    out.flush().await.map_err(storage_error)?;
    if range.is_some() {
        out.sync_data().await.map_err(storage_error)?;
    }
    drop(out);
    if length.is_some_and(|n| n != size) {
        return Err(ApiError::bad_request("incomplete upload"));
    }
    if size == 0 {
        return Err(ApiError::bad_request("upload is empty"));
    }
    size += offset;
    if !last {
        return Ok((StatusCode::ACCEPTED, success(json!({"offset":size}))).into_response());
    }
    path.disable_cleanup(false);
    let mut staged = Staged {
        path: Some(path),
        size,
        resumable: range.is_some(),
    };
    Ok(run_json(move || {
        let _range = range;
        use std::io::Read;
        let mut prefix = Vec::new();
        std::fs::File::open(staged.path.as_deref().expect("staged file"))
            .and_then(|f| f.take(4096).read_to_end(&mut prefix))
            .map_err(|_| ApiError::internal("cannot read upload"))?;
        let _permit = permit;
        let marker = staged.path.as_deref().map(resume::link_marker);
        let result = persist_upload(
            &state,
            &metadata,
            &prefix,
            Some(&mut staged),
            CaptureMeta::default(),
        );
        // A resumed transfer that fails for a reason that may pass (the library is busy, a
        // disk error, Read-Only Mode) keeps its staged file: the client resumes by sending the last byte again.
        // A bad file (checksum mismatch, not an image, a duplicate name) is discarded.
        let mut kept_for_resume = false;
        if let (Err(error), Some(path)) = (&result, staged.path.as_mut())
            && staged.resumable
            && (error.status.is_server_error() || error.status == StatusCode::LOCKED)
        {
            path.disable_cleanup(true);
            kept_for_resume = true;
        }
        // The marker may go once nothing shares the stored original any more: the staging name
        // is gone, or it is deliberately kept because the library's link was cleaned up. If the
        // delete of the staging name failed (a scanner holding the file open on Windows), the
        // marker stays and the name is never resumed.
        let part = staged.path.as_deref().map(FsPath::to_path_buf);
        drop(staged.path.take());
        if let Some(marker) = marker
            && (kept_for_resume || part.is_none_or(|part| !part.exists()))
        {
            let _ = std::fs::remove_file(marker);
        }
        result
    })
    .await)
}

/// The fully received file of a streamed upload. Dropping it deletes the file unless
/// [`tempfile::TempPath::disable_cleanup`] was set.
struct Staged {
    path: Option<tempfile::TempPath>,
    size: u64,
    /// Whether the file is the prefix of a resumable transfer.
    resumable: bool,
}

fn persist_upload(
    state: &DaemonState,
    body: &Value,
    data: &[u8],
    mut staged: Option<&mut Staged>,
    meta: CaptureMeta,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let filename = body
        .get("filename")
        .and_then(Value::as_str)
        .and_then(sanitize_filename)
        .ok_or_else(|| ApiError::bad_request("filename is required"))?;
    let mime = body.get("mimeType").and_then(Value::as_str);
    let tags = string_list_field(body, "tags")?.unwrap_or_default();
    let annotation = match optional_text_field(body, "annotation")? {
        Some(Some(text)) if !text.is_empty() => Some(text),
        _ => None,
    };
    let source_url = match optional_text_field(body, "url")? {
        Some(Some(text)) if !text.trim().is_empty() => Some(text.trim().to_string()),
        _ => None,
    };
    let folder_raw = match body.get("folderId") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Some(Value::Number(value)) => Some(value.to_string()),
        Some(_) => return Err(ApiError::bad_request("folderId must be a string")),
    };
    let uploads = upload_root(state)?.join("uploads");
    let size_bytes = staged.as_ref().map_or(data.len() as u64, |s| s.size);
    let staged_path: Option<PathBuf> = staged
        .as_ref()
        .and_then(|s| s.path.as_deref())
        .map(FsPath::to_path_buf);
    let hash = if let Some(path) = &staged_path {
        phoenix_media::hash::blake3_file(path)
            .map_err(|_| ApiError::internal("cannot hash upload"))?
    } else {
        phoenix_media::hash::blake3_bytes(data)
    };
    if let Some(expected) = body.get("expectedBlake3").and_then(Value::as_str) {
        let actual: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Upload checksum mismatch. Send the file again from the start.",
            ));
        }
    }

    // Everything CPU-heavy happens before the writer mutex is taken.
    let (stem, name_ext) = match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 => {
            (stem.to_string(), normalize_ext(ext))
        }
        _ => (filename.clone(), String::new()),
    };
    let sniffed = crate::original::sniff_image_mime(data);
    let ext = if !name_ext.is_empty() {
        name_ext
    } else {
        mime.and_then(ext_for_mime)
            .or_else(|| sniffed.and_then(ext_for_mime))
            .unwrap_or("bin")
            .to_string()
    };
    let stored_name = format!("{stem}.{ext}");
    // Catalog dimensions and previews use the upright space of UIImage and edited copies;
    // HEIF/AVIF apply their native transforms in `phoenix_media::heif`, everything else via EXIF.
    let probe = if phoenix_media::heif::is_heif_or_avif_ext(&ext) {
        let image = if let Some(path) = &staged_path {
            phoenix_media::heif::decode_heif_or_avif_file(path)
        } else {
            phoenix_media::heif::decode_heif_or_avif_bytes(data)
        };
        image.map(|img| probe_image(&img))
    } else if phoenix_media::raw::is_raw_ext(&ext) {
        let image = if let Some(path) = &staged_path {
            phoenix_media::raw::decode_raw_file(path, 0)
        } else {
            phoenix_media::raw::decode_raw_bytes(data)
        };
        image.map(|img| probe_image(&img))
    } else if sniffed.is_some() || ext == "psd" || kind_for(&ext, false) == MediaKind::Image {
        if let Some(path) = &staged_path {
            let reader = || {
                image::ImageReader::open(path)
                    .ok()?
                    .with_guessed_format()
                    .ok()
            };
            let psd_dims = phoenix_media::psd::psd_dimensions_file(path)
                .or_else(|| phoenix_media::psd::psd_dimensions_bytes(data));
            let dimensions = psd_dims.or_else(|| reader().and_then(|r| r.into_dimensions().ok()));
            reader()
                .and_then(decode_oriented)
                .or_else(|| phoenix_media::ingest::decode_oriented_file(path))
                .map(|decoded| {
                    phoenix_media::ingest::probe_image_with_dimensions(&decoded, psd_dims)
                })
                .or_else(|| dimensions.map(|(width, height)| dimensions_only(width, height)))
        } else {
            let psd_dims = phoenix_media::psd::psd_dimensions_bytes(data);
            phoenix_media::ingest::decode_oriented_bytes(data)
                .map(|decoded| {
                    phoenix_media::ingest::probe_image_with_dimensions(&decoded, psd_dims)
                })
                .or_else(|| psd_dims.map(|(width, height)| dimensions_only(width, height)))
        }
    } else if phoenix_media::font::is_font_ext(&ext) {
        if let Some(path) = &staged_path {
            phoenix_media::ingest::probe_font_file(path)
        } else {
            phoenix_media::ingest::probe_font_bytes(data)
        }
    } else if phoenix_media::model3d::is_3d_model_ext(&ext) {
        if let Some(path) = &staged_path {
            phoenix_media::ingest::probe_model3d_isolated_file(path, &ext)
        } else {
            phoenix_media::ingest::probe_model3d_bytes(data, Some(&ext))
        }
    } else {
        None
    };
    // ImageIO reports display dimensions after EXIF orientation for HEIF/AVIF originals.
    let probe = probe.or_else(|| {
        if !phoenix_media::heif::is_heif_or_avif_ext(&ext) || data.get(4..8) != Some(b"ftyp") {
            return None;
        }
        let read = |name: &str| {
            u32::try_from(body.get(name)?.as_u64()?)
                .ok()
                .filter(|d| (1..=250_000).contains(d))
        };
        Some(dimensions_only(
            read("displayWidth")?,
            read("displayHeight")?,
        ))
    });
    // The extended WebP header's animation flag is present even in the streaming prefix.
    let animated_webp = data.get(0..4) == Some(b"RIFF")
        && data.get(8..16) == Some(b"WEBPVP8X")
        && data.get(20).is_some_and(|flags| flags & 2 != 0);
    let kind = kind_for(&ext, animated_webp);
    // A file without a preview of its own (a bookmark) takes the one it was sent with.
    let probe = probe.or_else(|| {
        let preview = meta.preview.as_deref()?;
        image::ImageReader::new(std::io::Cursor::new(preview))
            .with_guessed_format()
            .ok()
            .and_then(decode_oriented)
            .map(|decoded| probe_image(&decoded))
    });
    let mut probe = probe.unwrap_or_default();

    let backup_id = body.get("backupLibraryId").and_then(Value::as_str);
    // Short critical section 1: resolve the folder and look for a duplicate.
    let session_id = current_session_id();
    let folder_id = {
        let db = lock_db_writable(state)?;
        verify_backup_library(&db, backup_id)?;
        if let Some(source_id) = meta.inherit_folders_from {
            ensure_item_unlocked(state, &db, session_id, source_id)?;
            let source_item = db
                .get_item(source_id)
                .map_err(storage)?
                .ok_or_else(|| ApiError::not_found("Image not found"))?;
            for &fid in &source_item.folders {
                ensure_folder_unlocked(state, &db, session_id, fid)?;
            }
        }
        let folder_id = match &folder_raw {
            Some(raw) => {
                let fid = resolve_folder_id(&db, raw)?
                    .ok_or_else(|| ApiError::not_found(format!("folder {raw} not found")))?;
                ensure_folder_unlocked(state, &db, session_id, FolderId(fid))?;
                Some(fid)
            }
            None => None,
        };
        if meta.inherit_folders_from.is_none()
            && let Some(existing) = find_duplicate_unlocked(state, &db, session_id, &hash)?
        {
            return duplicate_response(&db, existing);
        }
        folder_id
    };

    // Write the files without holding the database lock.
    let eagle_id = new_eagle_id()?;
    let info_dir = uploads.join(format!("{eagle_id}.info"));
    std::fs::create_dir_all(&info_dir)
        .map_err(|error| ApiError::internal(format!("create upload dir: {error}")))?;
    let cleanup = |error: ApiError| {
        let _ = std::fs::remove_dir_all(&info_dir);
        error
    };
    let write = |path: PathBuf, bytes: &[u8]| -> Result<(), ApiError> {
        std::fs::write(&path, bytes)
            .map_err(|error| ApiError::internal(format!("write {}: {error}", path.display())))
    };
    if let Some(staged) = staged.as_mut() {
        let target = info_dir.join(&stored_name);
        // A resumable prefix is linked, not moved: it stays in staging until the database row
        // exists, so a transient failure below leaves the upload resumable.
        let linked = staged.resumable
            && staged_path.as_deref().is_some_and(|path| {
                // The marker is written first and removed once the staging name is gone, so a
                // kill in between leaves proof that the two names share one file.
                let marker = resume::link_marker(path);
                if std::fs::write(&marker, b"").is_err() {
                    return false;
                }
                let linked = std::fs::hard_link(path, &target).is_ok();
                if !linked {
                    let _ = std::fs::remove_file(&marker);
                }
                linked
            });
        if !linked {
            staged.resumable = false;
            if let Some(path) = staged.path.take() {
                path.persist_noclobber(&target)
                    .map_err(|e| cleanup(storage_error(e.error)))?;
            }
        }
    } else {
        write(info_dir.join(&stored_name), data).map_err(cleanup)?;
    }
    // Videos are probed from the stored copy (ffprobe/ffmpeg need a file), still before the
    // database lock is taken. Missing tools just leave the item without dimensions and poster.
    if kind == MediaKind::Video
        && let Some(video) = probe_video(
            &phoenix_media::video::FfmpegVideoPipeline::new(),
            &info_dir.join(&stored_name),
        )
    {
        probe = video;
    }
    let uploaded_exif = if kind == MediaKind::Image && phoenix_db::exif::is_exif_capable_ext(&ext) {
        probe_exif_row_for_file(ItemId(0), &info_dir.join(&stored_name), now_ms())
    } else {
        None
    };
    if let Some(thumb) = &probe.thumb {
        write(
            info_dir.join(format!("{stem}_thumbnail.{}", thumb.ext)),
            &thumb.bytes,
        )
        .map_err(cleanup)?;
    }

    // Read, parse, and evaluate auto-filing rules BEFORE acquiring the global SQLite write lock
    // so file I/O and JSON parsing never contend with database writers.
    let initial_rating = meta.rating.unwrap_or(0);
    let rule_input = phoenix_core::auto_filing::ItemInput {
        name: stem.clone(),
        ext: ext.clone(),
        kind,
        width: probe.width,
        height: probe.height,
        url: source_url.clone(),
        tags: tags.clone(),
        rating: initial_rating,
        favourite: false,
    };
    let pre_filing_plan = crate::rules_api::evaluate_capture_rules_unlocked(state, &rule_input);

    // Short critical section 2: insert (re-checking for a concurrent identical upload and
    // re-verifying source folder locks for inherited edited copies under the writer lock).
    let mut db = lock_db_writable(state).map_err(cleanup)?;
    verify_backup_library(&db, backup_id).map_err(cleanup)?;
    let inherited_folders = if let Some(source_id) = meta.inherit_folders_from {
        ensure_item_unlocked(state, &db, session_id, source_id).map_err(cleanup)?;
        let source_item = db
            .get_item(source_id)
            .map_err(storage)
            .map_err(cleanup)?
            .ok_or_else(|| cleanup(ApiError::not_found("Image not found")))?;
        for &fid in &source_item.folders {
            ensure_folder_unlocked(state, &db, session_id, fid).map_err(cleanup)?;
        }
        Some(source_item.folders)
    } else {
        if let Some(existing) =
            find_duplicate_unlocked(state, &db, session_id, &hash).map_err(cleanup)?
        {
            let _ = std::fs::remove_dir_all(&info_dir);
            return duplicate_response(&db, existing);
        }
        None
    };
    let mut tag_assignments = replace_tags(&db, &tags, "upload").map_err(cleanup)?;
    let (mut folders, final_rating, final_favourite) = if let Some(source_folders) =
        inherited_folders
    {
        (source_folders, initial_rating, false)
    } else {
        let (filing_plan, auto_folders) = crate::rules_api::resolve_capture_plan(
            state,
            &db,
            folder_id.map(FolderId),
            pre_filing_plan,
        );
        if !filing_plan.add_tags.is_empty() {
            let existing_ids: HashSet<TagId> = tag_assignments.iter().map(|t| t.tag_id).collect();
            for assignment in replace_tags(
                &db,
                &filing_plan.add_tags,
                phoenix_core::auto_filing::AUTO_FILING_ACTOR,
            )
            .map_err(cleanup)?
            {
                if !existing_ids.contains(&assignment.tag_id) {
                    tag_assignments.push(assignment);
                }
            }
        }
        let mut folders: Vec<FolderId> = folder_id.map(FolderId).into_iter().collect();
        for fid in auto_folders {
            if !folders.contains(&fid) {
                folders.push(fid);
            }
        }
        (
            folders,
            filing_plan.set_star.unwrap_or(initial_rating),
            filing_plan.set_favourite.unwrap_or(false),
        )
    };
    if let Some(fid) = folder_id.map(FolderId)
        && !folders.contains(&fid)
    {
        folders.push(fid);
    }
    let timestamp = now_ms();
    let item = Item {
        // Placeholder: the real id is allocated inside the insert transaction.
        id: ItemId(0),
        eagle_id: EagleId(eagle_id),
        name: stem,
        ext,
        kind,
        size_bytes,
        width: probe.width,
        height: probe.height,
        duration_ms: probe.duration_ms,
        created_at_ms: meta.created_at_ms.unwrap_or(timestamp),
        modified_at_ms: timestamp,
        rating: final_rating,
        content_rating: ContentRating::Unrated,
        favourite: final_favourite,
        seen: false,
        trashed_at_ms: None,
        url: source_url,
        annotation,
        blake3_hash: Some(hash),
        phash: probe.phash,
        thumbhash: None,
        folders,
        tags: tag_assignments,
        palettes: probe.palettes,
        eagle_extra_json: None,
    };
    // The id is allocated and the row inserted in one `BEGIN IMMEDIATE` transaction with a plain
    // `INSERT`: the desktop's Eagle sync allocates ids from the same table, and an id read
    // outside the write lock could be taken by it before this insert (and an upsert would have
    // replaced that item).
    let numeric = phoenix_db::items::insert_item_allocating_id(&mut db, &item)
        .map_err(storage)
        .map_err(cleanup)?
        .0;
    if let Some(mut exif_row) = uploaded_exif {
        exif_row.item_id = ItemId(numeric);
        let _ = phoenix_db::exif::upsert_item_exif(db.conn(), &exif_row);
    }
    // The row exists: the staged name may share its inode with the stored original (hard
    // link), so it must never be resumed (truncated) again, whatever happens next.
    if let Some(staged) = staged.as_mut() {
        staged.resumable = false;
    }
    let mut json = item_json_by_id(&db, numeric)?;
    finish_write(state, db)?;
    json["duplicate"] = Value::Bool(false);
    Ok(json)
}

/// Maximum number of BLAKE3 hashes accepted in one `POST /api/item/check-hashes` request.
pub(crate) const MAX_CHECK_HASHES_BATCH: usize = 256;
/// Maximum request body size for `POST /api/item/check-hashes` (256 × 64-char hex + JSON overhead).
pub(crate) const MAX_CHECK_HASHES_BODY_BYTES: usize = 64 * 1024;

fn backup_library_id(db: &PhoenixDb) -> Result<String, ApiError> {
    let seed: String = db
        .conn()
        .query_row(
            "SELECT value FROM schema_meta WHERE key='camera_backup_id'",
            [],
            |row| row.get(0),
        )
        .map_err(sql_err("read backup identity"))?;
    let root = read_library_root(db)?.unwrap_or_default();
    Ok(blake3::hash(format!("{seed}:{root}").as_bytes())
        .to_hex()
        .to_string())
}

fn verify_backup_library(db: &PhoenixDb, expected: Option<&str>) -> Result<(), ApiError> {
    if let Some(expected) = expected
        && expected != backup_library_id(db)?
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "Backup library changed",
        ));
    }
    Ok(())
}

/// Batch pre-upload deduplication check. Accepts `{"hashes": ["<64-char lowercase hex>", ...]}`
/// (up to 256 hashes) and returns `{"existing": ["<hex>", ...]}` for active non-trashed items.
pub async fn check_hashes(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || check_hashes_impl(&state, &body)).await
}

fn check_hashes_impl(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let raw_hashes = match body.get("hashes") {
        Some(Value::Array(hashes)) => hashes,
        _ => {
            return Err(ApiError::bad_request(
                "hashes must be an array of 64-character lowercase hex strings",
            ));
        }
    };
    if raw_hashes.len() > MAX_CHECK_HASHES_BATCH {
        return Err(ApiError::bad_request(format!(
            "at most {MAX_CHECK_HASHES_BATCH} hashes per request"
        )));
    }
    let mut hashes = HashSet::new();
    for value in raw_hashes {
        let hash = value
            .as_str()
            .filter(|s| !s.bytes().any(|c| c.is_ascii_uppercase()))
            .and_then(|s| blake3::Hash::from_hex(s).ok())
            .ok_or_else(|| ApiError::bad_request("expected a lowercase BLAKE3 hash"))?;
        hashes.insert(*hash.as_bytes());
    }
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    let id = backup_library_id(&db)?;
    if let Some(expected) = body.get("backupLibraryId")
        && expected.as_str() != Some(&id)
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "Backup library changed",
        ));
    }
    let mut existing = Vec::new();
    if !hashes.is_empty() {
        let locked = state
            .locked_folder_ids_for(&db, current_session_id())
            .map_err(storage)?;
        let mut sql = format!(
            "SELECT DISTINCT lower(hex(blake3_hash)) FROM items
             WHERE blake3_hash IN ({}) AND trashed_at_ms IS NULL",
            placeholders(0, hashes.len())
        );
        let mut args = hashes
            .into_iter()
            .map(|h| SqlValue::Blob(h.to_vec()))
            .collect();
        append_excluded_folders_clause(&mut sql, &mut args, "items.id", &locked);
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare hash lookup"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |row| {
                row.get::<_, String>(0)
            })
            .map_err(sql_err("query existing hashes"))?;
        for row in rows {
            existing.push(row.map_err(sql_err("read existing hash"))?);
        }
    }
    Ok(json!({ "existing": existing, "backupLibraryId": id }))
}

/// Active unlocked item with the same content hash, if any. Items in folders locked for
/// `session_id` are ignored so uploading a file never reveals whether a locked vault holds it.
fn find_duplicate_unlocked(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    hash: &[u8; 32],
) -> Result<Option<u32>, ApiError> {
    let locked = state
        .locked_folder_ids_for(db, session_id)
        .map_err(storage)?;
    let mut sql = String::from(
        "SELECT i.id FROM items i WHERE i.blake3_hash = ?1 AND i.trashed_at_ms IS NULL",
    );
    let mut args = vec![SqlValue::Blob(hash.to_vec())];
    append_excluded_folders_clause(&mut sql, &mut args, "i.id", &locked);
    sql.push_str(" ORDER BY i.id LIMIT 1");
    let existing: Option<i64> = db
        .conn()
        .query_row(&sql, rusqlite::params_from_iter(args), |row| row.get(0))
        .optional()
        .map_err(sql_err("look up duplicate"))?;
    Ok(existing.map(|id| id as u32))
}

/// Maximum number of URLs accepted in one `POST /api/item/checkUrls` request.
pub(crate) const MAX_CHECK_URLS_BATCH: usize = 256;
/// Maximum request body size for `POST /api/item/checkUrls`.
pub(crate) const MAX_CHECK_URLS_BODY_BYTES: usize = 128 * 1024;

/// Batch read-only pre-save URL deduplication check for the browser Clipper and clients.
/// Accepts `{"urls": ["https://...", ...]}` (up to 256 URLs) and returns active non-trashed
/// matches, strictly excluding items inside locked folders (`session_id = 0` for extensions).
pub async fn check_urls(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || check_urls_impl(&state, &body)).await
}

fn check_urls_impl(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let raw_urls = match body.get("urls") {
        Some(Value::Array(urls)) => urls,
        _ => return Err(ApiError::bad_request("urls must be an array of strings")),
    };
    if raw_urls.len() > MAX_CHECK_URLS_BATCH {
        return Err(ApiError::bad_request(format!(
            "at most {MAX_CHECK_URLS_BATCH} urls per request"
        )));
    }
    let mut unique_urls: Vec<String> = Vec::with_capacity(raw_urls.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(raw_urls.len());
    for entry in raw_urls {
        let Some(raw) = entry.as_str() else {
            return Err(ApiError::bad_request("urls must contain strings"));
        };
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            unique_urls.push(trimmed.to_string());
        }
    }
    let mut existing: Vec<String> = Vec::new();
    let mut matches = serde_json::Map::new();
    if !unique_urls.is_empty() {
        let db = read_db(state)?;
        let _view = snapshot(&db)?;
        let caller = current_caller();
        // Browser extensions are always isolated with `session_id = None` (never inheriting unlocked vaults).
        let session_id = if caller.is_browser_extension {
            None
        } else {
            current_session_id()
        };
        let locked = state
            .locked_folder_ids_for(&db, session_id)
            .map_err(storage)?;
        let urls_json = serde_json::to_string(&unique_urls)
            .map_err(|e| ApiError::internal(format!("encode urls: {e}")))?;
        let mut sql = String::from(
            "SELECT i.url, i.eagle_id, i.name FROM items i
             WHERE i.trashed_at_ms IS NULL
               AND i.url IN (SELECT value FROM json_each(?1))",
        );
        let mut args = vec![SqlValue::Text(urls_json)];
        append_excluded_folders_clause(&mut sql, &mut args, "i.id", &locked);
        sql.push_str(" ORDER BY i.id ASC");
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare url lookup"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(sql_err("query existing urls"))?;
        for row in rows {
            let (url, eagle_id, name) = row.map_err(sql_err("read existing url"))?;
            if !matches.contains_key(&url) {
                existing.push(url.clone());
                matches.insert(url, json!({ "id": eagle_id, "name": name }));
            }
        }
    }
    Ok(json!({ "existing": existing, "matches": Value::Object(matches) }))
}

fn duplicate_response(db: &PhoenixDb, id: u32) -> Result<Value, ApiError> {
    let mut json = item_json_by_id(db, id)?;
    json["duplicate"] = Value::Bool(true);
    Ok(json)
}

#[cfg(test)]
mod staging_tests {
    use super::*;
    #[tokio::test]
    async fn stalled_body_releases_permit() {
        let slots = tokio::sync::Semaphore::new(1);
        let read = async {
            let _permit = slots.try_acquire().unwrap();
            next_chunk(
                &mut futures_util::stream::pending::<()>(),
                std::time::Duration::from_millis(10),
            )
            .await
        };
        assert_eq!(read.await.unwrap_err().status, StatusCode::REQUEST_TIMEOUT);
        assert!(slots.try_acquire().is_ok());
    }
    #[test]
    fn reserves_space_and_rejects_large_requests() {
        assert_eq!(
            check_capacity(1024, 512).unwrap_err().status,
            StatusCode::INSUFFICIENT_STORAGE
        );
        assert_eq!(
            check_capacity(STREAM_LIMIT + 1, u64::MAX)
                .unwrap_err()
                .status,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert!(check_capacity(STREAM_LIMIT, u64::MAX).is_ok());
    }
    #[test]
    fn removes_only_our_partial_uploads() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("staging");
        std::fs::create_dir(&stage).unwrap();
        for name in ["suzaku-one.partial", "other.partial", "suzaku-other.jpg"] {
            std::fs::write(stage.join(name), b"test").unwrap();
        }
        discard_interrupted_streams(tmp.path());
        assert!(!stage.join("suzaku-one.partial").exists());
        assert_eq!(stage.read_dir().unwrap().count(), 2);
    }
}

#[cfg(test)]
mod media_tests {
    use super::*;

    fn media(name: &str, ext: &str, kind: MediaKind) -> ItemMedia {
        ItemMedia {
            id: ItemId(1),
            eagle_id: "EAGLE0000001".into(),
            name: name.into(),
            ext: ext.into(),
            kind,
        }
    }

    fn fixture(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("dir");
        for file in files {
            std::fs::write(dir.path().join(file), file.as_bytes()).expect("write");
        }
        dir
    }

    fn picked(result: Result<PathBuf, ApiError>) -> Option<String> {
        result.ok().map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string()
        })
    }

    #[test]
    fn probe_then_scan_picks_the_same_file_as_the_full_scan() {
        use MediaKind::{Image, Video};
        type Case<'a> = (&'a str, &'a str, MediaKind, &'a [&'a str], Option<&'a str>);
        let cases: &[Case] = &[
            (
                "hero",
                "png",
                Image,
                &["metadata.json", "hero.png", "hero_thumbnail.png"],
                Some("hero_thumbnail.png"),
            ),
            (
                "thumb",
                "png",
                Image,
                &["metadata.json", "thumb.png", "_thumbnail.png"],
                Some("_thumbnail.png"),
            ),
            (
                "clip",
                "mp4",
                Video,
                &["metadata.json", "clip.mp4", "clip_thumbnail.jpg"],
                Some("clip_thumbnail.jpg"),
            ),
            (
                "pic",
                "jpg",
                Image,
                &["metadata.json", "pic.jpg"],
                Some("pic.jpg"),
            ),
            ("clip", "mp4", Video, &["metadata.json", "clip.mp4"], None),
            (
                "clip",
                "mp4",
                Video,
                &["metadata.json", "clip.mp4", "_thumbnail.png"],
                Some("_thumbnail.png"),
            ),
            // No metadata.json: the scanner's resolver fails and the fallback order applies.
            (
                "pic",
                "png",
                Image,
                &["pic.png", "pic_thumbnail.webp"],
                Some("pic_thumbnail.webp"),
            ),
            (
                "gone",
                "png",
                Image,
                &["_thumbnail.png"],
                Some("_thumbnail.png"),
            ),
            // An original whose own name ends in `_thumbnail`.
            (
                "shot_thumbnail",
                "png",
                Image,
                &[
                    "metadata.json",
                    "shot_thumbnail.png",
                    "shot_thumbnail_thumbnail.png",
                ],
                Some("shot_thumbnail_thumbnail.png"),
            ),
            // Sidecars the probe does not try must not lose to the full original.
            (
                "hero",
                "png",
                Image,
                &["metadata.json", "hero.png", "hero_thumbnail.bmp"],
                Some("hero_thumbnail.bmp"),
            ),
            (
                "hero",
                "png",
                Image,
                &["metadata.json", "hero.png", "hero_thumbnail.PNG"],
                Some("hero_thumbnail.PNG"),
            ),
            (
                "hero",
                "png",
                Image,
                &[
                    "metadata.json",
                    "hero.png",
                    "hero_thumbnail.bmp",
                    "_thumbnail.png",
                ],
                Some("hero_thumbnail.bmp"),
            ),
            // An item literally named `metadata.json` never probes the metadata file.
            (
                "metadata",
                "json",
                Image,
                &["metadata.json", "metadata_thumbnail.png", "pic.png"],
                Some("pic.png"),
            ),
            // A named sidecar next to a renamed original: the scan decides.
            (
                "hero",
                "png",
                Image,
                &["metadata.json", "other.jpg", "hero_thumbnail.png"],
                Some("other.jpg"),
            ),
            // The original was renamed on disk: only the scan can find it.
            (
                "renamed",
                "jpg",
                Image,
                &["metadata.json", "other.jpg"],
                Some("other.jpg"),
            ),
        ];
        for (name, ext, kind, files, expected) in cases {
            let dir = fixture(files);
            let item = media(name, ext, *kind);
            // Each fixture file contains its exact name. Compare what actually
            // opens, even on volumes where .png and .PNG resolve to the same file.
            let contents = |result: Result<PathBuf, ApiError>| {
                result
                    .ok()
                    .map(|path| std::fs::read_to_string(path).unwrap())
            };
            let scanned = contents(scan_thumbnail_file(dir.path(), &item));
            let found = contents(find_thumbnail_file(dir.path(), &item));
            assert_eq!(found, scanned, "{name}.{ext} in {files:?}");
            assert_eq!(found.as_deref(), *expected, "{name}.{ext} in {files:?}");
        }
    }

    #[test]
    fn probe_answers_common_layouts_without_listing_the_directory() {
        let dir = fixture(&["metadata.json", "hero.png", "hero_thumbnail.png"]);
        let item = media("hero", "png", MediaKind::Image);
        assert_eq!(
            picked(probe_thumbnail_file(dir.path(), &item).ok_or(ApiError::not_found("x"))),
            Some("hero_thumbnail.png".into())
        );
        // A renamed original, or one without a named sidecar, is left to the scan.
        let renamed = media("renamed", "png", MediaKind::Image);
        assert!(probe_thumbnail_file(dir.path(), &renamed).is_none());
        let bare = fixture(&["metadata.json", "pic.jpg", "_thumbnail.png"]);
        let pic = media("pic", "jpg", MediaKind::Image);
        assert!(probe_thumbnail_file(bare.path(), &pic).is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Search-only (`--x`): files can be opened by name but the directory cannot be listed.
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o100))
                .expect("chmod");
            let listable = std::fs::read_dir(dir.path()).is_ok(); // true when running as root
            let found = find_thumbnail_file(dir.path(), &item);
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod back");
            if !listable {
                assert_eq!(picked(found), Some("hero_thumbnail.png".into()));
            }
        }
    }

    #[test]
    fn probe_never_builds_paths_from_unsafe_names() {
        let outer = tempfile::tempdir().expect("outer");
        let info = outer.path().join("A.info");
        std::fs::create_dir_all(&info).expect("info");
        std::fs::write(outer.path().join("secret_thumbnail.png"), b"outside").expect("secret");
        std::fs::write(outer.path().join("secret.png"), b"outside").expect("secret");
        for name in [
            "../secret",
            "..\\secret",
            "",
            ".",
            "..",
            "a/b",
            "nul\0",
            "/abs",
        ] {
            let item = media(name, "png", MediaKind::Image);
            assert!(probe_thumbnail_file(&info, &item).is_none(), "{name:?}");
        }
        let item = media("secret", "../../x", MediaKind::Image);
        assert!(probe_thumbnail_file(&info, &item).is_none());
        assert!(is_plain_file_name("hero"));
        assert!(is_plain_file_name("hero.png"));
        #[cfg(windows)]
        assert!(
            !is_plain_file_name("C:foo"),
            "drive-relative names are rejected"
        );
    }

    #[test]
    fn media_roots_cache_success_retry_failure_and_refresh_on_containment_miss() {
        let base = tempfile::tempdir().expect("base");
        let uploads = base.path().join("uploads");
        let slot = RootSlot::default();
        // Missing root: not cached, so it is found once it appears.
        assert!(slot.contained(&uploads, "X.info").is_none());
        assert!(slot.0.read().unwrap().is_none());
        std::fs::create_dir_all(uploads.join("X.info")).expect("dirs");
        let dir = slot.contained(&uploads, "X.info").expect("found");
        assert_eq!(dir, uploads.canonicalize().unwrap().join("X.info"));
        assert!(slot.0.read().unwrap().is_some(), "success is cached");
        // A missing item directory is simply absent.
        assert!(slot.contained(&uploads, "Y.info").is_none());

        #[cfg(unix)]
        {
            // The configured root is a symlink that gets re-pointed after the old target is
            // removed: the cached root vanished, so the slot re-resolves and follows the link.
            let first = base.path().join("first");
            let second = base.path().join("second");
            std::fs::create_dir_all(first.join("Z.info")).expect("first");
            std::fs::create_dir_all(second.join("Z.info")).expect("second");
            let link = base.path().join("library");
            std::os::unix::fs::symlink(&first, &link).expect("link");
            let slot = RootSlot::default();
            let found = slot.contained(&link, "Z.info").expect("first root");
            assert!(found.starts_with(first.canonicalize().unwrap()));
            std::fs::remove_dir_all(&first).expect("remove first");
            std::fs::remove_file(&link).expect("unlink");
            std::os::unix::fs::symlink(&second, &link).expect("relink");
            let found = slot.contained(&link, "Z.info").expect("re-resolved root");
            assert!(found.starts_with(second.canonicalize().unwrap()));

            // Re-pointed while the old target still exists: within the TTL the old root is still
            // used, but once it expires items resolve only under the new target and nothing is
            // served from the old one any more.
            let old = base.path().join("old");
            let new = base.path().join("new");
            std::fs::create_dir_all(old.join("OLDONLY.info")).expect("old");
            std::fs::create_dir_all(new.join("NEWONLY.info")).expect("new");
            let root_link = base.path().join("images");
            std::os::unix::fs::symlink(&old, &root_link).expect("link old");
            let slot = RootSlot::default();
            assert!(slot.contained(&root_link, "OLDONLY.info").is_some());
            std::fs::remove_file(&root_link).expect("unlink");
            std::os::unix::fs::symlink(&new, &root_link).expect("link new");
            assert!(
                slot.contained(&root_link, "NEWONLY.info").is_none(),
                "cached until the TTL passes"
            );
            slot.expire();
            let found = slot
                .contained(&root_link, "NEWONLY.info")
                .expect("new target");
            assert!(found.starts_with(new.canonicalize().unwrap()));
            assert!(
                slot.contained(&root_link, "OLDONLY.info").is_none(),
                "the old target is no longer served"
            );

            // The cached canonical root is itself replaced by a symlink elsewhere: the item
            // directory no longer canonicalizes under the cached root (containment miss), so
            // the slot re-resolves once and accepts it only under the fresh root.
            let third = base.path().join("third");
            let fourth = base.path().join("fourth");
            std::fs::create_dir_all(third.join("W.info")).expect("third");
            std::fs::create_dir_all(fourth.join("W.info")).expect("fourth");
            let slot = RootSlot::default();
            let found = slot.contained(&third, "W.info").expect("third root");
            assert!(found.starts_with(third.canonicalize().unwrap()));
            std::fs::remove_dir_all(&third).expect("remove third");
            std::os::unix::fs::symlink(&fourth, &third).expect("third -> fourth");
            let found = slot.contained(&third, "W.info").expect("refreshed root");
            assert!(found.starts_with(fourth.canonicalize().unwrap()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn item_dir_symlinked_outside_its_root_is_rejected() {
        let base = tempfile::tempdir().expect("base");
        let images = base.path().join("lib").join("images");
        std::fs::create_dir_all(&images).expect("images");
        let outside = base.path().join("outside.info");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, images.join("EVIL.info")).expect("link");
        let slot = RootSlot::default();
        assert!(slot.contained(&images, "EVIL.info").is_none());
    }

    #[test]
    fn etag_matching_accepts_weak_lists_and_star() {
        use crate::original::etag_matches;
        let tag = "\"abc-10\"";
        let check = |value: &str| etag_matches(&HeaderValue::from_str(value).unwrap(), tag);
        assert!(check("\"abc-10\""));
        assert!(check("W/\"abc-10\""));
        assert!(check("\"zzz\", W/\"abc-10\""));
        assert!(check("*"));
        assert!(!check("\"abc-11\""));
        assert!(!check("abc-10"));
    }
}

#[cfg(test)]
mod item_page_plan_tests {
    use super::*;

    /// A store with enough rows (and fresh statistics) for the planner to pick real plans.
    fn db() -> PhoenixDb {
        let db = PhoenixDb::open_in_memory().expect("db");
        db.conn()
            .execute_batch(
                "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM n WHERE id < 3000)
                 INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, created_at_ms,
                                    modified_at_ms, rating, tags_text, trashed_at_ms)
                 SELECT id, 'E' || id, 'n' || (id % 97), CASE WHEN id % 9 = 0 THEN 'gif' ELSE 'jpg' END,
                        'image', id % 501, id % 777, id % 555, id % 6, '',
                        CASE WHEN id % 50 = 0 THEN 1 END FROM n;
                 ANALYZE;",
            )
            .expect("seed");
        db
    }

    fn plan(db: &PhoenixDb, sql: &str) -> String {
        let mut stmt = db
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("explain");
        // The plan is fixed at prepare time; the keyset placeholders only need some value.
        let unbound = vec![SqlValue::Integer(0); stmt.parameter_count()];
        let rows = stmt
            .query_map(rusqlite::params_from_iter(unbound), |row| {
                row.get::<_, String>(3)
            })
            .expect("plan rows");
        rows.map(|row| row.expect("plan row"))
            .collect::<Vec<_>>()
            .join(" | ")
    }

    #[test]
    fn every_sort_walks_a_covering_index_with_and_without_a_cursor() {
        let db = db();
        for field in ["CREATED", "MODIFIED", "NAME", "RATING", "SIZE"] {
            for prefix in ["", "-"] {
                let sort = ItemSort::parse(Some(&format!("{prefix}{field}")), 0);
                let order = sort.order_sql();
                let first = plan(
                    &db,
                    &format!(
                        "SELECT i.id FROM items i WHERE 1 = 1 AND i.trashed_at_ms IS NULL \
                         ORDER BY {order} LIMIT 50"
                    ),
                );
                let after = plan(
                    &db,
                    &format!(
                        "SELECT i.id FROM items i WHERE 1 = 1 AND i.trashed_at_ms IS NULL \
                         AND {} ORDER BY {order} LIMIT 50",
                        sort.after_sql(0)
                    ),
                );
                for (page, plan) in [("first", &first), ("after", &after)] {
                    assert!(
                        plan.contains("COVERING INDEX idx_items_active_")
                            && !plan.contains("TEMP B-TREE"),
                        "{prefix}{field} {page}: {plan}"
                    );
                }
                // The cursor seeks into the index instead of skipping rows.
                assert!(
                    after.contains('<') || after.contains('>'),
                    "{prefix}{field} after: {after}"
                );
            }
        }
    }

    #[test]
    fn a_structured_extension_filter_uses_the_extension_index() {
        let db = db();
        let params = HashMap::from([("dsl".to_string(), "ext:GIF".to_string())]);
        let filter = build_item_filter(&db, &params)
            .expect("filter")
            .expect("some");
        let sort = ItemSort::parse(Some("-CREATED"), 0);
        let plan = plan(
            &db,
            &format!(
                "SELECT i.id FROM items i WHERE 1 = 1{} ORDER BY {} LIMIT 50",
                filter.where_sql.replace("?1", "'gif'"),
                sort.order_sql()
            ),
        );
        assert!(
            plan.contains("idx_items_active_ext_created") && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
    }

    #[test]
    fn cursors_round_trip_and_reject_garbage() {
        let cursor = ItemCursor {
            sort: ItemSort::parse(Some("-NAME"), 9),
            key: vec![SqlValue::Text("Ünï \"code\"".into())],
            id: 42,
        };
        assert_eq!(
            ItemCursor::decode(&cursor.encode()).expect("decode"),
            cursor
        );
        let rating = ItemCursor {
            sort: ItemSort::parse(Some("RATING"), 9),
            key: vec![SqlValue::Integer(3), SqlValue::Integer(-5)],
            id: 7,
        };
        assert_eq!(
            ItemCursor::decode(&rating.encode()).expect("decode"),
            rating
        );
        let encode = |token: Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token.to_string())
        };
        for bad in [
            "%%%".to_string(),
            encode(json!({"v": 2, "f": "NAME", "d": true, "s": 0, "k": ["a"], "i": 1})),
            encode(json!({"v": 1, "f": "NAME", "d": true, "s": 0, "k": [1], "i": 1})),
            encode(json!({"v": 1, "f": "RATING", "d": true, "s": 0, "k": [1], "i": 1})),
            encode(json!({"v": 1, "f": "BOGUS", "d": true, "s": 0, "k": [1], "i": 1})),
        ] {
            assert!(ItemCursor::decode(&bad).is_err(), "{bad}");
        }
    }

    /// Populates `db()` with a realistic tag vocabulary (one very common tag, one medium tag,
    /// case-variant rare tags, a suggested-only tag, and dozens of small tags) so SQLite's
    /// planner has non-trivial `item_tags` statistics.
    fn tagged_db(analyze: bool) -> PhoenixDb {
        let db = db();
        db.conn()
            .execute_batch(
                "INSERT INTO tags (id, name) VALUES
                    (1, 'common'),
                    (2, 'medium'),
                    (3, 'rare'),
                    (4, 'Rare'),
                    (5, 'suggested_only');
                 WITH RECURSIVE extra(n) AS (SELECT 6 UNION ALL SELECT n + 1 FROM extra WHERE n < 65)
                 INSERT INTO tags (id, name) SELECT n, 'extra_' || n FROM extra;

                 -- 'common': 2000 confirmed items
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT id, 1, 0, 'test', 0 FROM items WHERE id % 3 != 0;
                 -- 'medium': 300 confirmed items
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT id, 2, 0, 'test', 0 FROM items WHERE id % 10 = 0;
                 -- 'rare': 5 confirmed items (ids 1..=5)
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT id, 3, 0, 'test', 0 FROM items WHERE id <= 5;
                 -- 'Rare': 4 confirmed items (ids 10..=13)
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT id, 4, 0, 'test', 0 FROM items WHERE id BETWEEN 10 AND 13;
                 -- 'suggested_only': 20 suggested-only items, 0 confirmed
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT id, 5, 1, 'test', 0 FROM items WHERE id <= 20;
                 -- 60 small tags with 4 items each
                 WITH RECURSIVE extra(n) AS (SELECT 6 UNION ALL SELECT n + 1 FROM extra WHERE n < 65),
                                k(j) AS (SELECT 0 UNION ALL SELECT j + 1 FROM k WHERE j < 3)
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT (n * 10) + j, n, 0, 'test', 0 FROM extra CROSS JOIN k;",
            )
            .expect("seed tags");
        if analyze {
            db.conn().execute_batch("ANALYZE;").expect("analyze");
        } else {
            db.conn()
                .execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;")
                .expect("clear stats");
        }
        db
    }

    fn plan_for_filter(db: &PhoenixDb, filter: &ItemFilter, order_by: &str) -> String {
        plan_for_source(db, filter, "items i", Some(order_by))
    }

    fn plan_for_source(
        db: &PhoenixDb,
        filter: &ItemFilter,
        source: &str,
        order_by: Option<&str>,
    ) -> String {
        let mut args = filter.args.clone();
        let projection = if order_by.is_some() {
            "i.id"
        } else {
            "COUNT(*)"
        };
        let mut sql = format!(
            "{}SELECT {projection} FROM {source} WHERE 1 = 1{}",
            filter.prefix, filter.where_sql
        );
        if let Some(order) = order_by {
            let sort = ItemSort::parse(Some(order), 0);
            sql.push_str(&format!(" ORDER BY {} LIMIT ? OFFSET ?", sort.order_sql()));
            args.extend([SqlValue::Integer(50), SqlValue::Integer(0)]);
        }
        let mut stmt = db
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("explain");
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |row| {
                row.get::<_, String>(3)
            })
            .expect("plan rows");
        rows.map(|row| row.expect("plan row"))
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// The rows main returned: the unprobed filter (`build_item_filter`, which bulk windows
    /// also use) over plain `items i`.
    fn reference_rows(
        db: &PhoenixDb,
        params: &HashMap<String, String>,
        sort: &ItemSort,
        limit: usize,
        offset: usize,
        after: Option<&ItemCursor>,
    ) -> Vec<(i64, Vec<SqlValue>)> {
        match build_item_filter(db, params).unwrap() {
            Some(filter) => {
                item_rows(db, filter, "items i", sort, limit, offset, after, true).unwrap()
            }
            None => Vec::new(),
        }
    }

    /// Probes may change a plan, never the rows, their order, pages or counts.
    #[test]
    fn planned_filters_return_the_unprobed_rows_for_every_sort_and_page() {
        let db = db();
        db.conn()
            .execute_batch(
                "INSERT INTO folders(id,name) VALUES (1,'photos'),(3,'wide'),(4,'wider');
                 INSERT INTO folders(id,name,parent_id) VALUES (2,'child',1);
                 -- A small tree with duplicate memberships and trashed members (50, 100).
                 INSERT INTO item_folders(item_id,folder_id) SELECT id,1 FROM items WHERE id%211=0;
                 INSERT INTO item_folders(item_id,folder_id)
                   SELECT id,2 FROM items WHERE id%211=0 OR id IN (7,50,100);
                 -- Raw memberships of 3 and 4 together pass the probe cap.
                 INSERT INTO item_folders(item_id,folder_id) SELECT id,3 FROM items;
                 INSERT INTO item_folders(item_id,folder_id) SELECT id,4 FROM items WHERE id%2=0;
                 INSERT INTO tags(id,name) VALUES (1,'common'),(2,'rare');
                 INSERT INTO item_tags(item_id,tag_id,suggested,source,updated_at_ms)
                   SELECT id,1,0,'test',0 FROM items WHERE id%3!=0;
                 INSERT INTO item_tags(item_id,tag_id,suggested,source,updated_at_ms)
                   SELECT id,2,0,'test',0 FROM items WHERE id%157=0 OR id=293;
                 UPDATE items SET favourite=1 WHERE id%97=0 OR id=50;
                 UPDATE items SET favourite=2 WHERE id=3;
                 UPDATE items SET name='needle '||name WHERE id%293=0 OR id=50;
                 UPDATE items SET annotation='common words' WHERE id%4!=0;
                 INSERT INTO item_comments(item_id,comment_id,kind,body,created_at_ms,modified_at_ms)
                   SELECT id,'c'||id,'item','needle in a comment',0,0 FROM items WHERE id%389=0;
                 INSERT INTO item_comments(item_id,comment_id,kind,body,created_at_ms,modified_at_ms)
                   VALUES (293,'dup','item','needle twice',0,0),(100,'t','item','needle',0,0),
                          (4,'w','item','common',0,0);
                 ANALYZE;",
            )
            .unwrap();
        let cases: &[&[(&str, &str)]] = &[
            &[],
            &[("favourite", "true")],
            &[("favorite", "false")],
            &[("dsl", "is:favorite")],
            &[("folders", "1"), ("includeSubfolders", "true")],
            &[("folders", "2")],
            &[("folders", "3,4")],
            &[("dsl", "folder:photos")],
            &[("dsl", "folder:wide")],
            &[("keyword", "needle")],
            &[("keyword", "common")],
            &[("dsl", "common")],
            &[("keyword", "ne")],
            &[("dsl", "needle ne")],
            &[("dsl", "folder:photos needle")],
            &[("dsl", "folder:wide common")],
            &[
                ("folders", "1"),
                ("includeSubfolders", "true"),
                ("favourite", "true"),
            ],
            &[("folders", "3,4"), ("favourite", "true")],
            &[("dsl", "#rare needle")],
            &[("dsl", "#rare common")],
            &[("tags", "common"), ("keyword", "needle")],
            &[("dsl", "is:favorite common"), ("ext", "jpg")],
            &[("favourite", "true"), ("includeTrashed", "true")],
            &[("keyword", "needle"), ("includeTrashed", "true")],
            &[("folders", "3,4"), ("ext", "gif")],
        ];
        // Every sort field, both directions between them.
        let sorts = ["CREATED", "-MODIFIED", "NAME", "-SIZE", "-RATING", "RANDOM"];
        // A window long enough for every selective case to seek, short enough to stay fast.
        const WINDOW: usize = 200;
        for analyzed in [true, false] {
            if !analyzed {
                db.conn()
                    .execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;")
                    .unwrap();
            }
            // Each probe outcome must occur, or the comparison proves nothing about it.
            let (mut seek, mut favourite_index, mut random_favourite) = (false, false, false);
            let (mut combined_text, mut separate_text, mut count_differs) = (false, false, false);
            for case in cases {
                let base: HashMap<String, String> = case
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect();
                let planned = |usage| plan_item_filter(&db, &base, usage).unwrap().unwrap();
                let (page, _) = planned(FilterUse::Page(8));
                let (all, source) = planned(FilterUse::Page(WINDOW));
                let (count, _) = planned(FilterUse::Count);
                seek |= all.where_sql.contains("+i.trashed_at_ms");
                favourite_index |= source.contains("idx_items_active_fav");
                combined_text |= all.where_sql.contains("UNION ALL");
                separate_text |= page.where_sql.contains(") OR i.id IN (");
                count_differs |= count.where_sql != page.where_sql;
                let expected_count = count_rows(
                    &db,
                    build_item_filter(&db, &base).unwrap().unwrap(),
                    "items i",
                )
                .unwrap();
                assert_eq!(
                    count_matching_items(&db, &base).unwrap(),
                    expected_count,
                    "{analyzed} {case:?}"
                );

                for order in sorts {
                    let mut params = base.clone();
                    params.insert("orderBy".into(), order.into());
                    params.insert("seed".into(), "7".into());
                    let label = format!("{analyzed} {case:?} {order}");
                    random_favourite |=
                        order == "RANDOM" && source.contains("idx_items_active_fav");
                    let sort = requested_sort(&params);
                    let all = reference_rows(&db, &params, &sort, WINDOW, 0, None);
                    let ids: Vec<u32> = all.iter().map(|(id, _)| *id as u32).collect();
                    assert_eq!(
                        ids.len() as u64,
                        expected_count.min(WINDOW as u64),
                        "{label}"
                    );
                    assert_eq!(
                        query_item_ids(&db, &params, WINDOW, 0).unwrap(),
                        ids,
                        "{label}"
                    );
                    for (limit, offset) in [(8, 0), (8, 8), (5, 37)] {
                        let want: Vec<u32> = ids.iter().copied().skip(offset).take(limit).collect();
                        assert_eq!(
                            query_item_ids(&db, &params, limit, offset).unwrap(),
                            want,
                            "{label} {limit}@{offset}"
                        );
                    }
                    let (mut walked, mut cursor) = (Vec::new(), None);
                    for _ in 0..3 {
                        let (page, next) = query_item_ids_after(&db, &params, 8, cursor).unwrap();
                        walked.extend(page);
                        cursor = next;
                        if cursor.is_none() {
                            break;
                        }
                    }
                    assert_eq!(walked, ids[..ids.len().min(24)], "{label} keyset");
                    if let Some((id, key)) = all.get(30) {
                        let deep = ItemCursor {
                            sort,
                            key: key.clone(),
                            id: *id,
                        };
                        let want: Vec<u32> = ids.iter().copied().skip(31).take(8).collect();
                        let (page, _) = query_item_ids_after(&db, &params, 8, Some(deep)).unwrap();
                        assert_eq!(page, want, "{label} deep keyset");
                    }
                }
            }
            assert!(
                seek && favourite_index && random_favourite,
                "{analyzed}: seek {seek} favourite {favourite_index} random {random_favourite}"
            );
            assert!(
                combined_text && separate_text && count_differs,
                "{analyzed}: combined {combined_text} separate {separate_text} count {count_differs}"
            );
        }
    }

    #[test]
    fn selective_filters_seek_candidates_and_preserve_page_order() {
        let db = db();
        db.conn()
            .execute_batch(
                "INSERT INTO folders(id,name) VALUES (1,'photos');
                 INSERT INTO folders(id,name,parent_id) VALUES (2,'child',1);
                 INSERT INTO item_folders(item_id,folder_id) VALUES (1,1),(2,1),(1,2),(4,2),(50,2);
                 UPDATE items SET favourite=1 WHERE id IN (1,2,4,50);
                 UPDATE items SET favourite=2 WHERE id=3;
                 UPDATE items SET name='needle' WHERE id IN (1,50);
                 UPDATE items SET name='NEEDLE' WHERE id=4;
                 INSERT INTO item_comments(item_id,comment_id,kind,body,created_at_ms,modified_at_ms)
                    VALUES (1,'a','item','needle',0,0),(2,'b','item','needle',0,0),
                           (2,'c','item','needle again',0,0);
                 ANALYZE;",
            )
            .unwrap();
        for analyzed in [true, false] {
            if !analyzed {
                db.conn()
                    .execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;")
                    .unwrap();
            }
            for (key, value, index) in [
                ("favourite", "true", "idx_items_active_fav"),
                ("dsl", "is:favorite", "idx_items_active_fav"),
                ("folders", "1", "idx_item_folders_folder"),
                ("dsl", "folder:photos", "idx_item_folders_folder"),
                ("keyword", "needle", "items_fts"),
            ] {
                let mut params = HashMap::from([
                    (key.to_string(), value.to_string()),
                    ("includeSubfolders".into(), "true".into()),
                ]);
                let (count_filter, count_source) = plan_item_filter(&db, &params, FilterUse::Count)
                    .unwrap()
                    .unwrap();
                let count_plan = plan_for_source(&db, &count_filter, count_source, None);
                assert!(count_plan.contains(index), "{count_plan}");
                assert_eq!(count_matching_items(&db, &params).unwrap(), 3);
                let (filter, source) = plan_item_filter(&db, &params, FilterUse::Page(50))
                    .unwrap()
                    .unwrap();
                for (order, expected) in [
                    ("-MODIFIED", [4, 2, 1]),
                    ("CREATED", [1, 2, 4]),
                    ("NAME", [2, 1, 4]),
                    ("-SIZE", [4, 2, 1]),
                    ("RATING", [1, 2, 4]),
                ] {
                    params.insert("orderBy".into(), order.into());
                    let plan = plan_for_source(&db, &filter, source, Some(order));
                    assert!(
                        plan.contains(index)
                            && (plan.contains("SEARCH i USING INTEGER PRIMARY KEY")
                                || plan.contains("INDEX idx_items_active_fav")),
                        "{analyzed} {key}={value} {order}: {plan}"
                    );
                    assert_eq!(query_item_ids(&db, &params, 3, 0).unwrap(), expected);
                    assert_eq!(query_item_ids(&db, &params, 2, 1).unwrap(), expected[1..]);
                    let (mut page, next) = query_item_ids_after(&db, &params, 2, None).unwrap();
                    assert!(next.is_some());
                    let (last, end) = query_item_ids_after(&db, &params, 2, next).unwrap();
                    assert!(end.is_none());
                    page.extend(last);
                    assert_eq!(page, expected);
                }
                params.insert("includeTrashed".into(), "true".into());
                params.insert("orderBy".into(), "CREATED".into());
                assert_eq!(query_item_ids(&db, &params, 5, 0).unwrap(), [1, 2, 4, 50]);
                assert_eq!(count_matching_items(&db, &params).unwrap(), 4);
            }
        }
    }

    #[test]
    fn short_tokens_keep_comment_matches_and_legacy_like_semantics() {
        let db = db();
        db.conn()
            .execute_batch(
                "UPDATE items SET name='needle' WHERE id=1;
                 INSERT INTO item_comments(item_id,comment_id,kind,body,created_at_ms,modified_at_ms)
                 VALUES (1,'a','item','猫',0,0),(2,'b','item','needle 猫',0,0),
                        (3,'c','item','needle',0,0),(3,'d','item','other',0,0);",
            )
            .unwrap();
        for (key, value, indexed) in [
            ("keyword", "猫", false),
            ("keyword", "needle 猫", false),
            ("dsl", "needle 猫", true),
        ] {
            let params = HashMap::from([
                (key.to_string(), value.to_string()),
                ("ext".into(), "jpg".into()),
            ]);
            let (filter, _) = plan_item_filter(&db, &params, FilterUse::Page(5))
                .unwrap()
                .unwrap();
            assert_eq!(filter.where_sql.contains("items_fts MATCH"), indexed);
            assert_eq!(query_item_ids(&db, &params, 5, 0).unwrap(), [2, 1]);
            assert_eq!(count_matching_items(&db, &params).unwrap(), 2);
        }
        // A multi-token FTS expression must still match within a single document.
        let params = HashMap::from([("keyword".into(), "needle other".into())]);
        assert_eq!(count_matching_items(&db, &params).unwrap(), 0);
    }

    #[test]
    fn broad_filters_keep_active_sort_indexes_available_at_the_cap() {
        let db = db();
        // db() starts with 2,940 active rows. Bring each candidate list to exactly the cap,
        // which neither a count nor the largest page may drive by rowid.
        db.conn().execute_batch(
            "WITH RECURSIVE n(id) AS (SELECT 3001 UNION ALL SELECT id+1 FROM n WHERE id<4156)
                 INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms)
                 SELECT id,'E'||id,'wide','jpg','image',id,id FROM n;
                 UPDATE items SET name='wide',favourite=1 WHERE trashed_at_ms IS NULL;
                 INSERT INTO folders(id,name) VALUES(1,'photos');
                 INSERT INTO item_folders(item_id,folder_id) SELECT id,1 FROM items WHERE trashed_at_ms IS NULL;",
        ).unwrap();
        for (key, value) in [
            ("folders", "1"),
            ("keyword", "wide"),
            ("favorite", "true"),
            ("dsl", "folder:photos"),
        ] {
            let params = HashMap::from([
                (key.to_string(), value.to_string()),
                ("ext".into(), "jpg".into()),
            ]);
            for usage in [FilterUse::Count, FilterUse::Page(100_000)] {
                let (filter, source) = plan_item_filter(&db, &params, usage).unwrap().unwrap();
                assert_eq!(source, "items i", "{key}");
                assert!(!filter.where_sql.contains("+i.trashed_at_ms"), "{key}");
            }
            let (filter, _) = plan_item_filter(&db, &params, FilterUse::Page(50))
                .unwrap()
                .unwrap();
            // SQLite may prefer rowids. Verify the active sort index remains legal.
            let plan = plan_for_source(
                &db,
                &filter,
                "items i INDEXED BY idx_items_active_modified_cov",
                Some("-MODIFIED"),
            );
            assert!(!plan.contains("TEMP B-TREE"), "{key}: {plan}");
            assert_eq!(
                query_item_ids(&db, &params, 3, 0).unwrap(),
                [4156, 4155, 4154]
            );
        }
    }

    #[test]
    fn broad_text_page_walks_the_active_sort_index_after_analyze() {
        let db = PhoenixDb::open_in_memory().unwrap();
        db.conn()
            .execute_batch(
                "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM n WHERE id<5000)
                 INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms,trashed_at_ms)
                 SELECT id,'E'||id,CASE WHEN id%137=0 THEN 'rare' ELSE 'common' END,
                        'jpg','image',id,id%4,CASE WHEN id%19=0 THEN 1 END FROM n;
                 INSERT INTO item_comments(item_id,comment_id,kind,body,created_at_ms,modified_at_ms)
                 VALUES (1,'a','item','common',0,0),(137,'b','item','common',0,0);
                 ANALYZE;",
            )
            .unwrap();
        let params = HashMap::from([("keyword".into(), "common".into())]);
        let (filter, source) = plan_item_filter(&db, &params, FilterUse::Page(50))
            .unwrap()
            .unwrap();
        // Explain the actual first page without forcing an index. A single UNION list
        // can make SQLite seek and sort thousands of hits before returning 50 rows.
        let plan = plan_for_source(&db, &filter, source, Some("-MODIFIED"));
        assert!(
            plan.contains("COVERING INDEX idx_items_active_modified_cov")
                && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
        assert_eq!(count_matching_items(&db, &params).unwrap(), 4703);
        let (first, next) = query_item_ids_after(&db, &params, 50, None).unwrap();
        assert_eq!(first, query_item_ids(&db, &params, 50, 0).unwrap());
        assert!(next.is_some());
        assert_eq!(
            query_item_ids_after(&db, &params, 50, next).unwrap().0,
            query_item_ids(&db, &params, 50, 50).unwrap()
        );
    }

    #[test]
    fn pages_seek_only_when_every_candidate_fits_the_rows_needed() {
        let db = db();
        // 60 active matches per filter, spread through the library.
        db.conn()
            .execute_batch(
                "INSERT INTO folders(id,name) VALUES (1,'sixty');
                 INSERT INTO item_folders(item_id,folder_id) SELECT id,1 FROM items WHERE id%50=7;
                 UPDATE items SET favourite=1, annotation='sixty' WHERE id%50=7;
                 ANALYZE;",
            )
            .unwrap();
        for analyzed in [true, false] {
            if !analyzed {
                db.conn()
                    .execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;")
                    .unwrap();
            }
            for (key, value) in [
                ("folders", "1"),
                ("dsl", "folder:sixty"),
                ("keyword", "sixty"),
                ("favourite", "true"),
            ] {
                let params = HashMap::from([(key.to_string(), value.to_string())]);
                let seeks = |usage| {
                    let (filter, source) = plan_item_filter(&db, &params, usage).unwrap().unwrap();
                    filter.where_sql.contains("+i.trashed_at_ms") || source != "items i"
                };
                let label = format!("{analyzed} {key}={value}");
                // A 50-row page can stop early in sort order. 61 rows need every match.
                assert!(!seeks(FilterUse::Page(50)), "{label}");
                assert!(!seeks(FilterUse::Page(60)), "{label}");
                assert!(seeks(FilterUse::Page(61)), "{label}");
                // A count reads every match, so it seeks up to the full cap. Text keeps
                // separate lists for counts.
                assert_eq!(seeks(FilterUse::Count), key != "keyword", "{label}");
                assert_eq!(count_matching_items(&db, &params).unwrap(), 60, "{label}");
                let all = query_item_ids(&db, &params, 61, 0).unwrap();
                assert_eq!(all.len(), 60);
                assert_eq!(query_item_ids(&db, &params, 50, 0).unwrap(), all[..50]);
            }
        }
    }

    #[test]
    fn unseen_tag_filter_reflects_completed_seen_updates() {
        let db = tagged_db(true);
        let params = HashMap::from([
            ("dsl".into(), "#medium is:unseen".into()),
            ("keyword".into(), "needle".into()),
        ]);
        db.conn()
            .execute_batch(
                "UPDATE items SET name='needle' WHERE id IN (10,20,50);
                 UPDATE items SET seen=1 WHERE id=10;",
            )
            .unwrap();
        assert_eq!(query_item_ids(&db, &params, 5, 0).unwrap(), [20]);
        assert_eq!(count_matching_items(&db, &params).unwrap(), 1);
        assert_eq!(
            db.conn()
                .execute("UPDATE items SET seen=1 WHERE id IN (10,20) AND seen=0", [])
                .unwrap(),
            1
        );
        assert!(query_item_ids(&db, &params, 5, 0).unwrap().is_empty());
        assert_eq!(count_matching_items(&db, &params).unwrap(), 0);
    }

    #[test]
    fn tags_query_drives_rare_tag_from_index_and_short_circuits_missing() {
        for analyze in [true, false] {
            let db = tagged_db(analyze);
            // Single rare tag: seeks idx_item_tags_tag via LIST SUBQUERY and drives `items`
            // by INTEGER PRIMARY KEY rather than walking all items with a correlated tags join.
            let params = HashMap::from([("tags".to_string(), "rare".to_string())]);
            let filter = build_item_filter(&db, &params)
                .expect("filter")
                .expect("some");
            let plan = plan_for_filter(&db, &filter, "-MODIFIED");
            assert!(
                plan.contains("SEARCH i USING INTEGER PRIMARY KEY (rowid=?)")
                    && plan.contains("idx_item_tags_tag")
                    && plan.contains("LIST SUBQUERY")
                    && !plan.contains("CORRELATED")
                    && !plan.contains("tags AS t")
                    && !plan.contains("SEARCH t "),
                "analyze={analyze} single rare tag plan: {plan}"
            );
            // Nonexistent tag and wrong-case tag short-circuit immediately without querying items.
            for missing in ["nonexistent", "RARE", "rare,nonexistent"] {
                let params = HashMap::from([("tags".to_string(), missing.to_string())]);
                assert!(
                    build_item_filter(&db, &params).expect("filter").is_none(),
                    "analyze={analyze} expected None for tags={missing}"
                );
            }
            // Multi-tag where one tag has 0 confirmed rows short-circuits immediately.
            let params = HashMap::from([("tags".to_string(), "common,suggested_only".to_string())]);
            assert!(
                build_item_filter(&db, &params).expect("filter").is_none(),
                "analyze={analyze} expected None for tags=common,suggested_only"
            );
        }
    }

    #[test]
    fn multi_tag_query_drives_rarest_tag_and_checks_others_via_primary_key() {
        for analyze in [true, false] {
            let db = tagged_db(analyze);
            for raw in ["common,rare", "rare,common", "common,medium,rare"] {
                let params = HashMap::from([("tags".to_string(), raw.to_string())]);
                let filter = build_item_filter(&db, &params)
                    .expect("filter")
                    .expect("some");
                // The first bound arg must be the rarest tag id (3 = 'rare').
                assert_eq!(
                    filter.args.first(),
                    Some(&SqlValue::Integer(3)),
                    "analyze={analyze} raw={raw} args={:?} sql={}",
                    filter.args,
                    filter.where_sql
                );
                let plan = plan_for_filter(&db, &filter, "-MODIFIED");
                assert_eq!(
                    plan.matches("LIST SUBQUERY").count(),
                    1,
                    "analyze={analyze} raw={raw} expected single LIST SUBQUERY: {plan}"
                );
                assert!(
                    plan.contains("SEARCH i USING INTEGER PRIMARY KEY (rowid=?)")
                        && plan.contains("idx_item_tags_tag")
                        && plan.contains("CORRELATED SCALAR SUBQUERY")
                        && plan.contains("USING PRIMARY KEY (item_id=? AND tag_id=?)"),
                    "analyze={analyze} raw={raw} plan: {plan}"
                );
            }
        }
    }

    #[test]
    fn dsl_exclude_tag_uses_correlated_pk_probe_without_list_subquery() {
        for analyze in [true, false] {
            let db = tagged_db(analyze);
            // Single excluded tag id: correlated PK point lookup on (item_id=?, tag_id=?).
            let single_params = HashMap::from([("dsl".to_string(), "-tag:common".to_string())]);
            let single_filter = build_item_filter(&db, &single_params)
                .expect("filter")
                .expect("some");
            let single_plan = plan_for_filter(&db, &single_filter, "-MODIFIED");
            assert!(
                single_plan.contains("CORRELATED SCALAR SUBQUERY")
                    && single_plan.contains("USING PRIMARY KEY (item_id=? AND tag_id=?)")
                    && !single_plan.contains("LIST SUBQUERY")
                    && !single_plan.contains("TEMP B-TREE"),
                "analyze={analyze} dsl=-tag:common plan: {single_plan}"
            );

            // Multiple excluded tag ids (multiple terms or case variants): single correlated
            // point lookup via PK or covering (tag_id=?, suggested=?, item_id=?) — no LIST SUBQUERY.
            for expr in ["-tag:common -tag:medium", "-tag:rare"] {
                let params = HashMap::from([("dsl".to_string(), expr.to_string())]);
                let filter = build_item_filter(&db, &params)
                    .expect("filter")
                    .expect("some");
                let plan = plan_for_filter(&db, &filter, "-MODIFIED");
                let exact_point_probe = plan.contains("USING PRIMARY KEY (item_id=? AND tag_id=?)")
                    || plan.contains(
                        "USING COVERING INDEX idx_item_tags_tag (tag_id=? AND suggested=? AND item_id=?)",
                    );
                assert!(
                    plan.contains("CORRELATED SCALAR SUBQUERY")
                        && exact_point_probe
                        && !plan.contains("LIST SUBQUERY")
                        && !plan.contains("TEMP B-TREE"),
                    "analyze={analyze} dsl={expr} plan: {plan}"
                );
                assert_eq!(
                    plan.matches("CORRELATED SCALAR SUBQUERY").count(),
                    1,
                    "analyze={analyze} dsl={expr} expected one correlated probe: {plan}"
                );
            }
        }
    }

    #[test]
    fn dsl_multi_include_tag_drives_rarest_group_and_probes_rest_by_pk() {
        let db = tagged_db(true);
        // `rare` matches both 'rare' (id 3, 5 rows) and 'Rare' (id 4, 4 rows) = 9 rows total,
        // still far smaller than 'common' (id 1, 2000 rows).
        let params = HashMap::from([("dsl".to_string(), "tag:common tag:rare".to_string())]);
        let filter = build_item_filter(&db, &params)
            .expect("filter")
            .expect("some");
        assert_eq!(
            filter.args,
            vec![
                SqlValue::Integer(3),
                SqlValue::Integer(4),
                SqlValue::Integer(1),
            ],
            "sql={}",
            filter.where_sql
        );
        let plan = plan_for_filter(&db, &filter, "-MODIFIED");
        assert_eq!(
            plan.matches("LIST SUBQUERY").count(),
            1,
            "expected single LIST SUBQUERY: {plan}"
        );
        assert!(
            plan.contains("SEARCH i USING INTEGER PRIMARY KEY (rowid=?)")
                && plan.contains("idx_item_tags_tag")
                && plan.contains("CORRELATED SCALAR SUBQUERY")
                && plan.contains("USING PRIMARY KEY (item_id=? AND tag_id=?)"),
            "{plan}"
        );

        // When the multi-id group (`rare` = ids 3,4 -> 9 rows) is NOT the rarest (e.g., paired
        // with `extra_6` which has only 4 rows), the remaining multi-id EXISTS also probes by
        // exact point lookup without adding a second LIST SUBQUERY.
        let params = HashMap::from([("dsl".to_string(), "tag:rare tag:extra_6".to_string())]);
        let filter = build_item_filter(&db, &params)
            .expect("filter")
            .expect("some");
        assert_eq!(
            filter.args,
            vec![
                SqlValue::Integer(6),
                SqlValue::Integer(3),
                SqlValue::Integer(4),
            ],
            "sql={}",
            filter.where_sql
        );
        let plan = plan_for_filter(&db, &filter, "-MODIFIED");
        let exact_point_probe = plan.contains("USING PRIMARY KEY (item_id=? AND tag_id=?)")
            || plan.contains(
                "USING COVERING INDEX idx_item_tags_tag (tag_id=? AND suggested=? AND item_id=?)",
            );
        assert_eq!(
            plan.matches("LIST SUBQUERY").count(),
            1,
            "expected single LIST SUBQUERY: {plan}"
        );
        assert!(
            plan.contains("CORRELATED SCALAR SUBQUERY") && exact_point_probe,
            "{plan}"
        );
    }

    #[test]
    fn selectivity_probe_uses_covering_tag_index_with_limit() {
        let db = tagged_db(true);
        let single_plan = plan(
            &db,
            "SELECT COUNT(*) FROM (SELECT 1 FROM item_tags WHERE tag_id = ?1 AND suggested = 0 LIMIT ?2)",
        );
        assert!(
            single_plan.contains("idx_item_tags_tag") && !single_plan.contains("SCAN item_tags"),
            "single probe: {single_plan}"
        );
        let multi_plan = plan(
            &db,
            "SELECT COUNT(*) FROM (SELECT 1 FROM item_tags WHERE suggested = 0 AND tag_id IN (?1, ?2) LIMIT ?3)",
        );
        assert!(
            multi_plan.contains("idx_item_tags_tag") && !multi_plan.contains("SCAN item_tags"),
            "multi probe: {multi_plan}"
        );
    }
}
