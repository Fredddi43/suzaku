//! Trash routes: move items to the trash, restore them, and delete trashed items for good.
//!
//! * `POST /api/item/moveToTrash` `{itemIds}` — Eagle's route and body. One change set, so
//!   `POST /api/changeset/undo` with the returned `changeSetId` puts the items back.
//! * `POST /api/item/restoreFromTrash` `{itemIds}` — the reverse, also one undoable change set.
//! * `POST /api/item/deletePermanently` `{itemIds}` — deletes items that are already in the
//!   trash, for good. Not undoable, local daemon token only.
//! * `POST /api/item/emptyTrash` `{}` — the same for every trashed item. Not undoable, local
//!   daemon token only.
//!
//! Eagle's API has no restore or permanent delete; the last three follow the
//! `itemIds` shape of `moveToTrash`. Every route refuses with `423` while Suzaku Desktop's
//! Read-Only Mode is on ([`require_writable`]). Permanent deletion goes through the same
//! [`phoenix_db::items::purge_trash_in_tx`] as the desktop's Empty Trash, so items still in
//! Eagle's own trash are kept (they are Eagle's to empty) and only Suzaku's own
//! `uploads/<id>.info` copies are removed, never a file of the Eagle library.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use axum::{Extension, Json, extract::State, http::StatusCode, response::Response};
use phoenix_core::{ChangeOp, ItemId};
use serde_json::{Value, json};

use crate::api::{
    ApiError, Caller, begin_item_update, item_id_from_json, lock_db_writable, read_db,
    read_library_root, require_writable, resolve_item_ids_with_missing, run_json, snapshot,
    sql_err, storage,
};
use crate::comment_api::{apply_ops, caller_actor};
use crate::state::DaemonState;

/// Most items one call may carry.
pub const MAX_TRASH_ITEMS: usize = 10_000;

/// `itemIds` (Eagle) or `ids`: item ids as strings or numbers, 1 to [`MAX_TRASH_ITEMS`].
pub(crate) fn parse_item_ids(body: &Value) -> Result<Vec<String>, ApiError> {
    let list = match (body.get("itemIds"), body.get("ids")) {
        (Some(Value::Array(list)), None) | (None, Some(Value::Array(list))) => list,
        (Some(_), Some(_)) => {
            return Err(ApiError::bad_request("send itemIds or ids, not both"));
        }
        _ => {
            return Err(ApiError::bad_request(
                "itemIds must be an array of item ids",
            ));
        }
    };
    if !(1..=MAX_TRASH_ITEMS).contains(&list.len()) {
        return Err(ApiError::bad_request(format!(
            "A call carries 1 to {MAX_TRASH_ITEMS} item ids"
        )));
    }
    list.iter()
        .map(|id| {
            item_id_from_json(&json!({ "id": id }))
                .ok_or_else(|| ApiError::bad_request("itemIds must hold item ids"))
        })
        .collect()
}

/// One requested item: its numeric id, external id and whether it is in the trash now.
struct Target {
    id: u32,
    external: String,
    trashed: bool,
}

/// Resolves every raw id on a read snapshot, in request order without duplicates. Any id that
/// is not an item fails the whole call with `404`, before anything is written.
fn resolve_targets(state: &DaemonState, raws: &[String]) -> Result<Vec<Target>, ApiError> {
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    let (ids, mut missing) = resolve_item_ids_with_missing(&db, raws)?;
    if !missing.is_empty() {
        missing.truncate(20);
        return Err(ApiError::not_found(format!(
            "item not found: {}",
            missing.join(", ")
        )));
    }
    let mut rows: HashMap<u32, (String, bool)> = HashMap::with_capacity(ids.len());
    if !ids.is_empty() {
        let ids_json = serde_json::to_string(&ids)
            .map_err(|e| ApiError::internal(format!("encode trash target ids: {e}")))?;
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT id, eagle_id, trashed_at_ms IS NOT NULL
                 FROM items WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(sql_err("prepare trash state"))?;
        let found = stmt
            .query_map([ids_json], |row| {
                Ok((
                    row.get::<_, i64>(0)? as u32,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .map_err(sql_err("read trash state"))?;
        for row in found {
            let (id, external, trashed) = row.map_err(sql_err("read trash state row"))?;
            rows.insert(id, (external, trashed));
        }
    }
    Ok(ids
        .into_iter()
        .filter_map(|id| {
            let (external, trashed) = rows.remove(&id)?;
            Some(Target {
                id,
                external,
                trashed,
            })
        })
        .collect())
}

/// Moves items to the trash (`to_trash`) or restores them, as one change set by `actor`.
/// Items already where they should be are reported and left alone, so the change set's undo
/// never touches them.
pub(crate) fn set_trashed(
    state: &DaemonState,
    actor: &str,
    raws: &[String],
    to_trash: bool,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let targets = resolve_targets(state, raws)?;
    {
        let session_id = crate::api::current_session_id();
        let db = crate::api::read_db(state)?;
        let item_ids: Vec<ItemId> = targets.iter().map(|t| ItemId(t.id)).collect();
        crate::api::ensure_items_unlocked(state, &db, session_id, &item_ids)?;
    }
    let (todo, done): (Vec<&Target>, Vec<&Target>) =
        targets.iter().partition(|t| t.trashed != to_trash);
    let (moved_key, unchanged_key) = if to_trash {
        ("trashed", "alreadyTrashed")
    } else {
        ("restored", "notInTrash")
    };
    let unchanged: Vec<&str> = done.iter().map(|t| t.external.as_str()).collect();
    let reply = |change_set_id: Value, moved: Vec<&str>| {
        let mut reply = serde_json::Map::new();
        reply.insert("changeSetId".into(), change_set_id);
        reply.insert(moved_key.into(), json!(moved));
        reply.insert(unchanged_key.into(), json!(unchanged));
        Value::Object(reply)
    };
    if todo.is_empty() {
        return Ok(reply(Value::Null, Vec::new()));
    }
    let ops = todo
        .iter()
        .map(|t| {
            let item_id = ItemId(t.id);
            if to_trash {
                ChangeOp::MoveToTrash { item_id }
            } else {
                ChangeOp::RestoreFromTrash { item_id }
            }
        })
        .collect();
    let summary = match (to_trash, todo.len()) {
        (true, 1) => "Move 1 item to the trash".to_string(),
        (true, n) => format!("Move {n} items to the trash"),
        (false, 1) => "Restore 1 item from the trash".to_string(),
        (false, n) => format!("Restore {n} items from the trash"),
    };
    let change_set_id = apply_ops(state, actor, summary, ops).map_err(|error| {
        // The op log refuses an item another writer moved in the meantime.
        if error.status == StatusCode::BAD_REQUEST {
            ApiError::new(StatusCode::CONFLICT, error.message)
        } else {
            error
        }
    })?;
    let moved: Vec<&str> = todo.iter().map(|t| t.external.as_str()).collect();
    Ok(reply(json!(change_set_id), moved))
}

/// Permanently deletes trashed items: those in `raws` (every one must already be in the
/// trash, or nothing is deleted and the call answers `409`), or with `None` the whole trash.
pub(crate) fn purge(state: &DaemonState, raws: Option<&[String]>) -> Result<Value, ApiError> {
    require_writable(state)?;
    let session_id = crate::api::current_session_id();
    let scope: Option<Vec<Target>> = match raws {
        Some(raws) => {
            let targets = resolve_targets(state, raws)?;
            {
                let db = crate::api::read_db(state)?;
                let item_ids: Vec<ItemId> = targets.iter().map(|t| ItemId(t.id)).collect();
                crate::api::ensure_items_unlocked(state, &db, session_id, &item_ids)?;
            }
            let live: Vec<&str> = targets
                .iter()
                .filter(|t| !t.trashed)
                .map(|t| t.external.as_str())
                .take(20)
                .collect();
            if !live.is_empty() {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    format!(
                        "only items in the trash can be deleted permanently; move these to the \
                         trash first: {}",
                        live.join(", ")
                    ),
                ));
            }
            Some(targets)
        }
        None => None,
    };

    let db = lock_db_writable(state)?;
    if let Some(targets) = &scope {
        let item_ids: Vec<ItemId> = targets.iter().map(|t| ItemId(t.id)).collect();
        crate::api::ensure_items_unlocked(state, &db, session_id, &item_ids)?;
    }
    // Read before the delete and fail on error, so the uploads guard below can never run
    // without knowing where the Eagle library is.
    let library_root = read_library_root(&db)?.map(PathBuf::from);
    let locked_ids = state
        .locked_folder_ids_for(&db, session_id)
        .map_err(storage)?;
    let only: Option<Vec<i64>> = match &scope {
        Some(targets) => Some(targets.iter().map(|t| i64::from(t.id)).collect()),
        None if locked_ids.is_empty() => None,
        None => {
            let mut sql =
                String::from("SELECT i.id FROM items i WHERE i.trashed_at_ms IS NOT NULL");
            let mut args = Vec::new();
            crate::api::append_excluded_folders_clause(&mut sql, &mut args, "i.id", &locked_ids);
            let mut stmt = db
                .conn()
                .prepare(&sql)
                .map_err(sql_err("prepare unlocked trash"))?;
            let ids = stmt
                .query_map(rusqlite::params_from_iter(args), |r| r.get::<_, i64>(0))
                .map_err(sql_err("query unlocked trash"))?
                .collect::<rusqlite::Result<Vec<i64>>>()
                .map_err(sql_err("read unlocked trash"))?;
            Some(ids)
        }
    };
    let tx = begin_item_update(&db)?;
    let purged = phoenix_db::items::purge_trash_scoped_in_tx(&tx, only.as_deref(), only.is_none())
        .map_err(storage)?;
    tx.commit().map_err(sql_err("commit permanent delete"))?;
    if purged.rows_deleted > 0 {
        state.invalidate_index(&db);
    }
    drop(db);

    let upload_dirs_removed = match state.uploads_parent() {
        Some(data_dir) if !purged.eagle_ids.is_empty() => crate::maintenance::remove_upload_dirs(
            &data_dir.join("uploads"),
            library_root.as_deref(),
            &purged.eagle_ids,
        ),
        _ => 0,
    };
    let mut reply = json!({
        "deleted": purged.rows_deleted,
        "uploadDirsRemoved": upload_dirs_removed,
        "undoable": false,
    });
    match scope {
        Some(targets) => {
            // The purge deletes by id; an item it left is still in Eagle's own trash (or was
            // restored in the meantime).
            let deleted: HashSet<&str> = purged.eagle_ids.iter().map(String::as_str).collect();
            let (gone, kept): (Vec<&Target>, Vec<&Target>) = targets
                .iter()
                .partition(|t| deleted.contains(t.external.as_str()));
            reply["deletedIds"] = json!(gone.iter().map(|t| &t.external).collect::<Vec<_>>());
            reply["notDeleted"] = json!(kept.iter().map(|t| &t.external).collect::<Vec<_>>());
        }
        None => reply["keptInEagleTrash"] = json!(purged.kept_synced),
    }
    Ok(reply)
}

const FORBID_TRASH_PURGE: &str = "Only the local daemon token may delete items permanently";

/// `POST /api/item/moveToTrash` `{itemIds}` (Eagle).
pub async fn move_to_trash(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        let raws = parse_item_ids(&body)?;
        set_trashed(&state, caller_actor(caller), &raws, true)
    })
    .await
}

/// `POST /api/item/restoreFromTrash` `{itemIds}`.
pub async fn restore_from_trash(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        let raws = parse_item_ids(&body)?;
        set_trashed(&state, caller_actor(caller), &raws, false)
    })
    .await
}

/// `POST /api/item/deletePermanently` `{itemIds}` — trashed items only, not undoable.
pub async fn delete_permanently(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        caller.require_trusted(FORBID_TRASH_PURGE)?;
        let raws = parse_item_ids(&body)?;
        purge(&state, Some(&raws))
    })
    .await
}

/// `POST /api/item/emptyTrash` — every trashed item, not undoable.
pub async fn empty_trash(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
) -> Response {
    run_json(move || {
        caller.require_trusted(FORBID_TRASH_PURGE)?;
        purge(&state, None)
    })
    .await
}
