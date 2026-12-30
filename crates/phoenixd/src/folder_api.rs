//! Folder routes. The first three take Eagle's path and body:
//!
//! * `POST /api/folder/create` `{folderName, parent?}` (Eagle), plus `description` and `color`.
//! * `POST /api/folder/rename` `{folderId, newName}` (Eagle).
//! * `POST /api/folder/update` `{folderId, newName?, newDescription?, newColor?}` (Eagle), plus
//!   `parent` (a folder id, or `null` for the top level) and `index` to move it.
//! * `POST /api/folder/move` `{folderId, parent, index?}`: move under `parent` (`null` = top
//!   level) at sort position `index` (default last).
//! * `POST /api/folder/delete` `{folderId, mode?}`: `reparent` (default; subfolders move up) or
//!   `cascade` (the subtree goes too). Items are never deleted, only filed out.
//! * `GET /api/folder/listRecent` (Eagle): the 20 most recently changed folders.
//!
//! The writes are the desktop's own ([`phoenix_db::manage`]); none of them is an op-log change
//! set, so there is no API undo. Every write needs the local daemon token (a paired phone files
//! items with `item/update`, it does not reshape the tree) and is refused while Read-Only Mode is
//! on ([`require_writable`]). A folder is named by its Eagle id, its numeric id or a unique name.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use phoenix_core::FolderId;
use phoenix_db::PhoenixDb;
use phoenix_db::manage::{self, FolderDeleteMode};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};

use crate::api::{
    ApiError, Caller, FORBID_LOCKED_FOLDER, begin_item_update, current_session_id,
    ensure_folder_unlocked, finish_write, handle_trusted_route, json_string_raw, lock_db_writable,
    parse_eagle_color_hex, read_db, require_writable, resolve_folder_id, run_json, snapshot,
    sql_err, storage,
};
use crate::state::DaemonState;

/// Folders `GET /api/folder/listRecent` answers.
const RECENT_FOLDERS: usize = 20;
const FORBID_FOLDERS: &str = "Only the local daemon token may change folders";

/// A folder id given as a string or a number under one of `keys`.
fn folder_ref(body: &Value, keys: &[&str]) -> Option<Option<String>> {
    keys.iter().find_map(|key| match body.get(*key)? {
        Value::Null => Some(None),
        Value::String(raw) if raw.trim().is_empty() => Some(None),
        Value::String(raw) => Some(Some(raw.trim().to_string())),
        Value::Number(raw) => Some(Some(raw.to_string())),
        _ => None,
    })
}

fn resolve(db: &PhoenixDb, raw: &str) -> Result<FolderId, ApiError> {
    if let Some(id) = resolve_folder_id(db, raw)? {
        return Ok(FolderId(id));
    }
    // A unique name, as `item/update`'s folder lists accept.
    let mut stmt = db
        .conn()
        .prepare_cached("SELECT id FROM folders WHERE name = ?1 LIMIT 2")
        .map_err(sql_err("look up folder name"))?;
    let ids: Vec<u32> = stmt
        .query_map([raw], |row| row.get(0))
        .map_err(sql_err("look up folder name"))?
        .collect::<rusqlite::Result<_>>()
        .map_err(sql_err("read folder name"))?;
    match ids.as_slice() {
        [id] => Ok(FolderId(*id)),
        [] => Err(ApiError::not_found(format!("folder {raw} not found"))),
        _ => Err(ApiError::bad_request(format!(
            "folder name {raw} is ambiguous; use its id"
        ))),
    }
}

fn target(db: &PhoenixDb, body: &Value) -> Result<FolderId, ApiError> {
    let raw = folder_ref(body, &["folderId", "id"])
        .flatten()
        .ok_or_else(|| ApiError::bad_request("missing folderId"))?;
    resolve(db, &raw)
}

/// An Eagle colour name (`red`, `aqua`, …) or `#RRGGBB` as stored hex; `Some(None)` clears
/// (`none`, empty, `null`); `None` when the body leaves the colour alone.
fn color(body: &Value, keys: &[&str]) -> Result<Option<Option<String>>, ApiError> {
    let Some(value) = keys.iter().find_map(|key| body.get(*key)) else {
        return Ok(None);
    };
    let raw = match value {
        Value::Null => return Ok(Some(None)),
        Value::String(raw) => raw.trim(),
        _ => return Err(ApiError::bad_request("color must be a string")),
    };
    if raw.is_empty() || raw.eq_ignore_ascii_case("none") {
        return Ok(Some(None));
    }
    Ok(Some(Some(parse_eagle_color_hex(raw, true)?)))
}

/// Optional folder icon identifier; `Some(None)` clears (`none`, `default`, empty, `null`);
/// `None` leaves the icon unchanged.
fn folder_icon(body: &Value, keys: &[&str]) -> Result<Option<Option<String>>, ApiError> {
    let Some(value) = keys.iter().find_map(|key| body.get(*key)) else {
        return Ok(None);
    };
    let raw = match value {
        Value::Null => return Ok(Some(None)),
        Value::String(raw) => raw,
        _ => return Err(ApiError::bad_request("icon must be a string")),
    };
    let normalized = phoenix_core::Folder::normalize_icon_id(raw)
        .map_err(|err| ApiError::bad_request(err.to_string()))?;
    Ok(Some(normalized))
}

struct FolderRow {
    id: FolderId,
    eagle_id: Option<String>,
    name: String,
    description: Option<String>,
    parent_id: Option<u32>,
    modified_at_ms: i64,
    pinned: bool,
    eagle_extra_json: Option<String>,
}

fn build_folder_json(
    row: FolderRow,
    raw_items: i64,
    parent: Option<String>,
    children: Vec<String>,
    color: Option<String>,
    locked_set: &HashSet<FolderId>,
) -> Value {
    let is_locked = locked_set.contains(&row.id);
    let items = if is_locked { 0 } else { raw_items };
    let icon = row
        .eagle_extra_json
        .as_deref()
        .and_then(phoenix_core::Folder::icon_from_extra_json);
    let tips = phoenix_core::Folder {
        id: row.id,
        eagle_id: None,
        parent_id: row.parent_id.map(FolderId),
        name: String::new(),
        description: None,
        tags: Vec::new(),
        modified_at_ms: 0,
        sort_order: 0,
        cover_item_id: None,
        pinned: false,
        unseen_count: 0,
        item_count: 0,
        eagle_extra_json: row.eagle_extra_json,
    }
    .password_tips();
    let eagle_color = color
        .as_deref()
        .and_then(phoenix_eagle::sync_back::eagle_color_name);
    json!({
        "id": row.eagle_id.unwrap_or_else(|| row.id.0.to_string()),
        "numericId": row.id.0,
        "name": row.name,
        "description": row.description.unwrap_or_default(),
        "parent": parent,
        "children": children,
        "modificationTime": row.modified_at_ms,
        "pinned": row.pinned,
        "itemCount": items,
        "imageCount": items,
        "isLocked": is_locked,
        "passwordTips": tips,
        "color": color,
        "iconColor": eagle_color,
        "icon": icon,
        // Eagle's create/rename/update replies carry these keys.
        "images": [],
        "folders": [],
        "imagesMappings": {},
        "tags": [],
        "isExpand": true,
    })
}

/// The folder as Eagle's folder routes answer it, plus Suzaku's `numericId`, `parent`,
/// `itemCount` and `color`.
fn folder_json(
    conn: &rusqlite::Connection,
    id: FolderId,
    locked_set: &HashSet<FolderId>,
    colors: Option<&BTreeMap<String, String>>,
) -> Result<Value, ApiError> {
    let external = |conn: &rusqlite::Connection, id: u32| -> Result<String, ApiError> {
        let eagle: Option<String> = conn
            .prepare_cached("SELECT eagle_id FROM folders WHERE id = ?1")
            .and_then(|mut stmt| stmt.query_row([id], |r| r.get(0)))
            .map_err(sql_err("read folder id"))?;
        Ok(eagle.unwrap_or_else(|| id.to_string()))
    };
    let (row, raw_items) = conn
        .prepare_cached(
            "SELECT eagle_id, name, description, parent_id, modified_at_ms, pinned, eagle_extra_json,
                    (SELECT COUNT(*) FROM item_folders WHERE folder_id = folders.id)
             FROM folders WHERE id = ?1",
        )
        .and_then(|mut stmt| {
            stmt.query_row([id.0], |r| {
                Ok((
                    FolderRow {
                        id,
                        eagle_id: r.get(0)?,
                        name: r.get(1)?,
                        description: r.get(2)?,
                        parent_id: r.get(3)?,
                        modified_at_ms: r.get(4)?,
                        pinned: r.get(5)?,
                        eagle_extra_json: r.get(6)?,
                    },
                    r.get::<_, i64>(7)?,
                ))
            })
            .optional()
        })
        .map_err(sql_err("read folder"))?
        .ok_or_else(|| ApiError::not_found("folder not found"))?;
    let children: Vec<String> = conn
        .prepare_cached(
            "SELECT id, eagle_id FROM folders WHERE parent_id = ?1 ORDER BY sort_order, id",
        )
        .and_then(|mut stmt| {
            stmt.query_map([id.0], |r| {
                let cid: u32 = r.get(0)?;
                let eagle: Option<String> = r.get(1)?;
                Ok(eagle.unwrap_or_else(|| cid.to_string()))
            })?
            .collect::<rusqlite::Result<_>>()
        })
        .map_err(sql_err("read subfolders"))?;
    let parent = row
        .parent_id
        .map(|parent| external(conn, parent))
        .transpose()?;
    let color = match colors {
        Some(map) => map.get(&id.0.to_string()).cloned(),
        None => manage::read_folder_colors(conn).remove(&id.0.to_string()),
    };
    Ok(build_folder_json(
        row, raw_items, parent, children, color, locked_set,
    ))
}

/// Runs `write` in one write transaction, then refreshes the daemon's caches and answers the
/// folder `reply` names.
fn write_folder<F>(state: &DaemonState, write: F) -> Result<Value, ApiError>
where
    F: FnOnce(&PhoenixDb, &rusqlite::Transaction<'_>) -> Result<Option<FolderId>, ApiError>,
{
    require_writable(state)?;
    let session_id = current_session_id();
    let db = lock_db_writable(state)?;
    let tx = begin_item_update(&db)?;
    let reply = write(&db, &tx)?;
    let locked_set = state
        .locked_folder_set_for(&db, session_id)
        .map_err(storage)?;
    let json = reply
        .map(|id| folder_json(&tx, id, &locked_set, None))
        .transpose()?;
    tx.commit().map_err(sql_err("commit folder change"))?;
    state.bump_folder_rev();
    finish_write(state, db)?;
    Ok(json.unwrap_or(Value::Null))
}

fn create(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let name = json_string_raw(body, &["folderName", "name"])?
        .ok_or_else(|| ApiError::bad_request("missing folderName"))?;
    let description = json_string_raw(body, &["description"])?;
    let color = color(body, &["color", "iconColor"])?;
    let icon = folder_icon(body, &["icon"])?;
    let session_id = current_session_id();
    write_folder(state, |db, tx| {
        let parent = folder_ref(body, &["parent", "parentId"])
            .flatten()
            .map(|raw| resolve(db, &raw))
            .transpose()?;
        if let Some(parent_id) = parent {
            ensure_folder_unlocked(state, db, session_id, parent_id)?;
        }
        let folder = manage::create_folder_in_tx(tx, &name, parent).map_err(storage)?;
        if let Some(description) = &description {
            manage::set_folder_description(tx, folder.id, description).map_err(storage)?;
        }
        if let Some(Some(hex)) = &color {
            manage::set_folder_color(tx, folder.id, Some(hex)).map_err(storage)?;
        }
        if let Some(Some(icon_id)) = &icon {
            manage::set_folder_icon(tx, folder.id, Some(icon_id)).map_err(storage)?;
        }
        Ok(Some(folder.id))
    })
}

fn rename(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let name = json_string_raw(body, &["newName", "name"])?
        .ok_or_else(|| ApiError::bad_request("missing newName"))?;
    let session_id = current_session_id();
    write_folder(state, |db, tx| {
        let id = target(db, body)?;
        ensure_folder_unlocked(state, db, session_id, id)?;
        manage::rename_folder(tx, id, &name).map_err(storage)?;
        Ok(Some(id))
    })
}

/// Collects `(item_id, now_ms, eagle_id)` for items in `folder_id`'s subtree that are currently
/// public (not already in any password-protected folder) when `folder_id` is about to be moved
/// under a password-protected parent.
fn collect_subtree_vault_evictions(
    tx: &rusqlite::Transaction<'_>,
    folder_id: FolderId,
    new_parent: Option<FolderId>,
    all_protected: &[FolderId],
) -> Result<Vec<(u32, i64, String)>, ApiError> {
    let Some(parent_id) = new_parent else {
        return Ok(Vec::new());
    };
    if !all_protected.contains(&parent_id) || all_protected.contains(&folder_id) {
        return Ok(Vec::new());
    }
    let mut sql = String::from(
        "WITH RECURSIVE sub(id) AS (
             SELECT ?1
             UNION ALL
             SELECT f.id FROM folders f JOIN sub s ON f.parent_id = s.id
         )
         SELECT DISTINCT i.id, i.eagle_id
         FROM items i
         JOIN item_folders ifr ON ifr.item_id = i.id
         WHERE ifr.folder_id IN (SELECT id FROM sub)",
    );
    let mut args = vec![rusqlite::types::Value::Integer(i64::from(folder_id.0))];
    crate::api::append_excluded_folders_clause(&mut sql, &mut args, "i.id", all_protected);
    let evicted_at =
        phoenix_db::items::next_item_stamp(tx, crate::api::now_ms()).map_err(storage)?;
    let mut stmt = tx
        .prepare(&sql)
        .map_err(sql_err("prepare folder move evictions"))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args), |r| {
            Ok((r.get::<_, u32>(0)?, evicted_at, r.get::<_, String>(1)?))
        })
        .map_err(sql_err("query folder move evictions"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(sql_err("read folder move eviction"))?);
    }
    Ok(out)
}

fn update(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let name = json_string_raw(body, &["newName"])?;
    let description = json_string_raw(body, &["newDescription"])?;
    let color = color(body, &["newColor"])?;
    let icon = folder_icon(body, &["newIcon", "icon"])?;
    let parent = folder_ref(body, &["parent", "parentId"]);
    let index = index(body)?;
    if index.is_some() && parent.is_none() {
        return Err(ApiError::bad_request("index needs parent"));
    }
    if name.is_none()
        && description.is_none()
        && color.is_none()
        && icon.is_none()
        && parent.is_none()
    {
        return Err(ApiError::bad_request(
            "nothing to update: send newName, newDescription, newColor, newIcon or parent",
        ));
    }
    let session_id = current_session_id();
    let mut evictions = Vec::new();
    let res = write_folder(state, |db, tx| {
        let id = target(db, body)?;
        ensure_folder_unlocked(state, db, session_id, id)?;
        if let Some(name) = &name {
            manage::rename_folder(tx, id, name).map_err(storage)?;
        }
        if let Some(description) = &description {
            manage::set_folder_description(tx, id, description).map_err(storage)?;
        }
        if let Some(color) = &color {
            manage::set_folder_color(tx, id, color.as_deref()).map_err(storage)?;
        }
        if let Some(icon) = &icon {
            manage::set_folder_icon(tx, id, icon.as_deref()).map_err(storage)?;
        }
        if let Some(parent) = &parent {
            let parent = parent.as_deref().map(|raw| resolve(db, raw)).transpose()?;
            if let Some(parent_id) = parent {
                ensure_folder_unlocked(state, db, session_id, parent_id)?;
            }
            let lock_snap = state.folder_lock_snapshot(db).map_err(storage)?;
            evictions =
                collect_subtree_vault_evictions(tx, id, parent, &lock_snap.all_protected_ids)?;
            manage::move_folder_in_tx(tx, id, parent, index).map_err(storage)?;
        }
        Ok(Some(id))
    })?;
    if !evictions.is_empty() {
        state.record_vault_evictions(evictions);
    }
    Ok(res)
}

/// `index`: a sort position among the new siblings (`None` = last).
fn index(body: &Value) -> Result<Option<i64>, ApiError> {
    match body.get("index") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .filter(|index| *index >= 0)
            .map(Some)
            .ok_or_else(|| ApiError::bad_request("index must be a non-negative integer")),
    }
}

fn move_folder(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let parent = folder_ref(body, &["parent", "parentId"]).ok_or_else(|| {
        ApiError::bad_request("missing parent (a folder id, or null for the top level)")
    })?;
    let index = index(body)?;
    let session_id = current_session_id();
    let mut evictions = Vec::new();
    let res = write_folder(state, |db, tx| {
        let id = target(db, body)?;
        ensure_folder_unlocked(state, db, session_id, id)?;
        let parent = parent.as_deref().map(|raw| resolve(db, raw)).transpose()?;
        if let Some(parent_id) = parent {
            ensure_folder_unlocked(state, db, session_id, parent_id)?;
        }
        let lock_snap = state.folder_lock_snapshot(db).map_err(storage)?;
        evictions = collect_subtree_vault_evictions(tx, id, parent, &lock_snap.all_protected_ids)?;
        manage::move_folder_in_tx(tx, id, parent, index).map_err(storage)?;
        Ok(Some(id))
    })?;
    if !evictions.is_empty() {
        state.record_vault_evictions(evictions);
    }
    Ok(res)
}

fn delete(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let mode = match json_string_raw(body, &["mode"])?.as_deref() {
        None | Some("reparent") => FolderDeleteMode::Reparent,
        Some("cascade") => FolderDeleteMode::Cascade,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "mode must be reparent or cascade, not {other}"
            )));
        }
    };
    let session_id = current_session_id();
    let mut report = None;
    let mut removed_external = Vec::new();
    write_folder(state, |db, tx| {
        let id = target(db, body)?;
        let locked_set = state
            .locked_folder_set_for(db, session_id)
            .map_err(storage)?;
        if locked_set.contains(&id) {
            return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
        }
        if mode == FolderDeleteMode::Cascade && !locked_set.is_empty() {
            let subtree_locked: bool = tx
                .query_row(
                    "WITH RECURSIVE sub(id) AS (
                         SELECT ?1
                         UNION
                         SELECT f.id FROM folders f JOIN sub s ON f.parent_id = s.id
                     )
                     SELECT EXISTS(
                         SELECT 1 FROM sub WHERE id IN (
                             SELECT id FROM folders
                             WHERE eagle_extra_json IS NOT NULL
                               AND (instr(eagle_extra_json, 'password') > 0
                                    OR instr(eagle_extra_json, '\\u') > 0)
                         )
                     )",
                    [id.0],
                    |r| r.get(0),
                )
                .map_err(sql_err("check cascade locked descendants"))?;
            if subtree_locked {
                let mut stmt = tx
                    .prepare(
                        "WITH RECURSIVE sub(id) AS (
                             SELECT ?1
                             UNION
                             SELECT f.id FROM folders f JOIN sub s ON f.parent_id = s.id
                         ) SELECT id FROM sub",
                    )
                    .map_err(sql_err("prepare cascade subtree"))?;
                let sub_ids: Vec<u32> = stmt
                    .query_map([id.0], |r| r.get(0))
                    .map_err(sql_err("query cascade subtree"))?
                    .collect::<rusqlite::Result<_>>()
                    .map_err(sql_err("read cascade subtree"))?;
                if sub_ids
                    .into_iter()
                    .any(|sid| locked_set.contains(&FolderId(sid)))
                {
                    return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
                }
            }
        }
        let deleted = manage::delete_folder_in_tx(tx, id, mode, |conn, ids| {
            if !ids.is_empty() {
                let mut by_id = HashMap::with_capacity(ids.len());
                for chunk in ids.chunks(500) {
                    let placeholders = vec!["?"; chunk.len()].join(",");
                    let sql =
                        format!("SELECT id, eagle_id FROM folders WHERE id IN ({placeholders})");
                    let mut stmt = conn
                        .prepare(&sql)
                        .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
                    let params = rusqlite::params_from_iter(chunk.iter());
                    let rows = stmt
                        .query_map(params, |r| {
                            Ok((r.get::<_, u32>(0)?, r.get::<_, Option<String>>(1)?))
                        })
                        .map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
                    for row in rows {
                        let (fid, eagle) =
                            row.map_err(|e| phoenix_core::PhoenixError::Storage(e.to_string()))?;
                        by_id.insert(fid, eagle);
                    }
                }
                for id in ids {
                    let eagle = by_id.remove(id).flatten();
                    removed_external.push(eagle.unwrap_or_else(|| id.to_string()));
                }
            }
            Ok(())
        })
        .map_err(storage)?;
        report = Some(deleted);
        Ok(None)
    })?;
    let report = report.unwrap_or_default();
    Ok(json!({
        "removed": removed_external,
        "itemsFiledOut": report.detached_edges,
        "subfoldersMovedUp": report.reparented.len(),
        "undoable": false,
    }))
}

fn list_recent(state: &DaemonState) -> Result<Value, ApiError> {
    let session_id = current_session_id();
    let db = read_db(state)?;
    let locked_ids = state
        .locked_folder_ids_for(&db, session_id)
        .map_err(storage)?;
    let locked_set: HashSet<FolderId> = locked_ids.iter().copied().collect();
    let _view = snapshot(&db)?;
    let conn = db.conn();
    let rows: Vec<FolderRow> = conn
        .prepare_cached(
            "SELECT id, eagle_id, name, description, parent_id, modified_at_ms, pinned, eagle_extra_json
             FROM folders ORDER BY modified_at_ms DESC, id DESC LIMIT ?1",
        )
        .and_then(|mut stmt| {
            stmt.query_map([RECENT_FOLDERS as i64], |r| {
                Ok(FolderRow {
                    id: FolderId(r.get(0)?),
                    eagle_id: r.get(1)?,
                    name: r.get(2)?,
                    description: r.get(3)?,
                    parent_id: r.get(4)?,
                    modified_at_ms: r.get(5)?,
                    pinned: r.get(6)?,
                    eagle_extra_json: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()
        })
        .map_err(sql_err("read recent folders"))?;
    if rows.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let ids: Vec<u32> = rows.iter().map(|row| row.id.0).collect();
    let ids_json = serde_json::to_string(&ids)
        .map_err(|e| ApiError::internal(format!("encode recent folder ids: {e}")))?;

    let mut counts: HashMap<u32, i64> = HashMap::with_capacity(ids.len());
    {
        let mut count_sql = String::from(
            "SELECT ifr.folder_id, COUNT(*) FROM item_folders ifr
             JOIN items i ON i.id = ifr.item_id
             WHERE ifr.folder_id IN (SELECT value FROM json_each(?1))
               AND i.trashed_at_ms IS NULL",
        );
        let mut count_args = vec![rusqlite::types::Value::Text(ids_json.clone())];
        crate::api::append_excluded_folders_clause(
            &mut count_sql,
            &mut count_args,
            "ifr.item_id",
            &locked_ids,
        );
        count_sql.push_str(" GROUP BY ifr.folder_id");
        let mut stmt = conn
            .prepare(&count_sql)
            .map_err(sql_err("count recent folder items"))?;
        let mapped = stmt
            .query_map(rusqlite::params_from_iter(count_args), |r| {
                Ok((r.get::<_, u32>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(sql_err("count recent folder items"))?;
        for entry in mapped {
            let (fid, count) = entry.map_err(sql_err("count recent folder items"))?;
            counts.insert(fid, count);
        }
    }

    let mut children_by_parent: HashMap<u32, Vec<String>> = HashMap::with_capacity(ids.len());
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT parent_id, id, eagle_id FROM folders
                 WHERE parent_id IN (SELECT value FROM json_each(?1))
                 ORDER BY parent_id, sort_order, id",
            )
            .map_err(sql_err("read recent subfolders"))?;
        let mapped = stmt
            .query_map([&ids_json], |r| {
                let pid: u32 = r.get(0)?;
                let cid: u32 = r.get(1)?;
                let eagle: Option<String> = r.get(2)?;
                Ok((pid, eagle.unwrap_or_else(|| cid.to_string())))
            })
            .map_err(sql_err("read recent subfolders"))?;
        for entry in mapped {
            let (pid, child_external) = entry.map_err(sql_err("read recent subfolders"))?;
            children_by_parent
                .entry(pid)
                .or_default()
                .push(child_external);
        }
    }

    let mut parent_ids: Vec<u32> = rows.iter().filter_map(|row| row.parent_id).collect();
    parent_ids.sort_unstable();
    parent_ids.dedup();
    let mut parent_externals: HashMap<u32, String> = HashMap::with_capacity(parent_ids.len());
    if !parent_ids.is_empty() {
        let parents_json = serde_json::to_string(&parent_ids)
            .map_err(|e| ApiError::internal(format!("encode parent folder ids: {e}")))?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, eagle_id FROM folders
                 WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(sql_err("read parent folder ids"))?;
        let mapped = stmt
            .query_map([&parents_json], |r| {
                let pid: u32 = r.get(0)?;
                let eagle: Option<String> = r.get(1)?;
                Ok((pid, eagle.unwrap_or_else(|| pid.to_string())))
            })
            .map_err(sql_err("read parent folder ids"))?;
        for entry in mapped {
            let (pid, ext) = entry.map_err(sql_err("read parent folder ids"))?;
            parent_externals.insert(pid, ext);
        }
    }

    let colors = manage::read_folder_colors(conn);
    let folders = rows
        .into_iter()
        .map(|row| {
            let fid = row.id.0;
            let raw_items = counts.get(&fid).copied().unwrap_or(0);
            let parent = row.parent_id.map(|pid| {
                parent_externals
                    .get(&pid)
                    .cloned()
                    .unwrap_or_else(|| pid.to_string())
            });
            let children = children_by_parent.remove(&fid).unwrap_or_default();
            let color = colors.get(&fid.to_string()).cloned();
            build_folder_json(row, raw_items, parent, children, color, &locked_set)
        })
        .collect();
    Ok(Value::Array(folders))
}

/// The folder write behind `route` (`create`, `rename`, `update`, `move`, `delete`), for HTTP
/// and MCP alike.
pub(crate) fn run(state: &DaemonState, route: &str, body: &Value) -> Result<Value, ApiError> {
    match route {
        "create" => create(state, body),
        "rename" => rename(state, body),
        "update" => update(state, body),
        "move" => move_folder(state, body),
        "delete" => delete(state, body),
        other => Err(ApiError::not_found(format!("no folder route {other}"))),
    }
}

/// `POST /api/folder/create` (Eagle).
/// Allowed for trusted local callers and requests with a browser extension `Origin` (which still
/// run with `trusted = false` and `session_id = 0`, so locked parent folders remain inaccessible
/// and Read-Only Mode still returns `423 Locked`).
pub async fn folder_create(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        if !caller.trusted && !caller.is_browser_extension {
            return Err(ApiError::forbidden(FORBID_FOLDERS));
        }
        run(&state, "create", &body)
    })
    .await
}

/// `POST /api/folder/rename` (Eagle).
pub async fn folder_rename(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_FOLDERS, "rename", body, run).await
}

/// `POST /api/folder/update` (Eagle).
pub async fn folder_update(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_FOLDERS, "update", body, run).await
}

/// `POST /api/folder/move`.
pub async fn folder_move(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_FOLDERS, "move", body, run).await
}

/// `POST /api/folder/delete`.
pub async fn folder_delete(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_FOLDERS, "delete", body, run).await
}

/// `GET /api/folder/listRecent` (Eagle).
pub async fn folder_list_recent(State(state): State<DaemonState>) -> Response {
    run_json(move || list_recent(&state)).await
}

fn resolve_unlock_target(
    state: &DaemonState,
    caller: Caller,
    body: &Value,
) -> Result<(FolderId, FolderId, String), ApiError> {
    let db = read_db(state)?;
    let snap = state.folder_lock_snapshot(&db).map_err(storage)?;
    let _view = snapshot(&db)?;
    let id = target(&db, body)?;
    let unlocked_now =
        state.unlocked_folders_for_session(Some(caller.session_id), &snap.verifier_fingerprints);
    let Some(target_lock) =
        phoenix_core::folder_lock::resolve_unlock_target(&snap.protected_chains, id, &unlocked_now)
    else {
        return Err(ApiError::bad_request("folder is not password-protected"));
    };
    let Some(verifier) = snap.verifiers.get(&target_lock) else {
        return Err(ApiError::bad_request("folder is not password-protected"));
    };
    Ok((id, target_lock, verifier.clone()))
}

fn lock_impl(state: &DaemonState, caller: Caller, body: &Value) -> Result<Value, ApiError> {
    if caller.session_id == 0 {
        return Err(ApiError::forbidden("missing session for folder lock"));
    }
    let db = read_db(state)?;
    let snap = state.folder_lock_snapshot(&db).map_err(storage)?;
    let _view = snapshot(&db)?;
    let id = target(&db, body)?;
    let to_lock = phoenix_core::folder_lock::chain_relock_targets(
        &snap.protected_chains,
        &snap.direct_protected,
        id,
    );
    if to_lock.is_empty() {
        return Err(ApiError::bad_request("folder is not password-protected"));
    }
    state.clear_session_unlocks(caller.session_id, &to_lock);
    let locked_set = state
        .locked_folder_set_for(&db, Some(caller.session_id))
        .map_err(storage)?;
    folder_json(db.conn(), id, &locked_set, None)
}

fn too_many_unlock_attempts(retry_after: std::time::Duration) -> Response {
    let secs = retry_after.as_secs().max(1);
    let mut resp = ApiError::too_many_requests(format!(
        "Too many folder unlock attempts; try again in {secs}s"
    ))
    .into_response();
    if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

/// RAII guard ensuring an in-flight `(session_id, folder_id)` unlock slot is always released even
/// on early returns, panics, or dropped futures.
struct InFlightUnlockGuard {
    limiter: std::sync::Arc<std::sync::Mutex<crate::state::FolderUnlockLimiter>>,
    session_id: u64,
    folder_id: FolderId,
}

impl Drop for InFlightUnlockGuard {
    fn drop(&mut self) {
        if let Ok(mut limiter) = self.limiter.lock() {
            limiter.finish_target(self.session_id, self.folder_id);
        }
    }
}

/// `POST /api/folder/unlock` `{folderId | id, password}` — session-scoped folder unlock for
/// paired mobile and HTTP clients, with per-(session, folder) exponential backoff, single
/// in-flight verification per target, a global attempts-per-minute limit (`429 Too Many
/// Requests`), and bounded Argon2id concurrency.
pub async fn folder_unlock(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    if caller.session_id == 0 {
        return ApiError::forbidden("missing session for folder unlock").into_response();
    }
    let password = match json_string_raw(&body, &["password"]) {
        Ok(Some(s)) if !s.is_empty() => s,
        Ok(_) => return ApiError::bad_request("missing password").into_response(),
        Err(err) => return err.into_response(),
    };

    // Enforce the global rate limit BEFORE resolving the folder so probing arbitrary folder IDs
    // cannot bypass the global cap.
    let global_throttle = {
        let mut limiter = match state.unlock_limiter.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return ApiError::internal("unlock rate limiter poisoned").into_response();
            }
        };
        limiter.check_global_allowed(Instant::now())
    };
    if let Err(retry_after) = global_throttle {
        return too_many_unlock_attempts(retry_after);
    }

    let state_lookup = state.clone();
    let body_lookup = body.clone();
    let resolved = crate::api::spawn_blocking_with_caller(move || {
        resolve_unlock_target(&state_lookup, caller, &body_lookup)
    })
    .await;
    let (folder_id, target_lock, verifier) = match resolved {
        Ok(Ok(triple)) => triple,
        Ok(Err(err)) => return err.into_response(),
        Err(err) => {
            return ApiError::internal(format!("unlock lookup worker failed: {err}"))
                .into_response();
        }
    };

    // Enforce per-(session, folder) exponential backoff AND at most 1 in-flight verification per
    // target so a concurrent burst cannot slip past the 5-failure backoff.
    let target_throttle = {
        let mut limiter = match state.unlock_limiter.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return ApiError::internal("unlock rate limiter poisoned").into_response();
            }
        };
        limiter.try_begin_target(caller.session_id, target_lock, Instant::now())
    };
    if let Err(retry_after) = target_throttle {
        return too_many_unlock_attempts(retry_after);
    }
    let _in_flight = InFlightUnlockGuard {
        limiter: std::sync::Arc::clone(&state.unlock_limiter),
        session_id: caller.session_id,
        folder_id: target_lock,
    };

    let argon2_permit = if phoenix_core::folder_lock::is_argon2_verifier(&verifier) {
        match state.argon2_verify.clone().acquire_owned().await {
            Ok(permit) => Some(permit),
            Err(_) => {
                return ApiError::internal("argon2 verification limiter closed").into_response();
            }
        }
    } else {
        None
    };

    // Re-check per-(session, folder) backoff after waiting on `argon2_verify`.
    let post_permit_throttle = {
        let limiter = match state.unlock_limiter.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return ApiError::internal("unlock rate limiter poisoned").into_response();
            }
        };
        limiter.check_target_backoff(caller.session_id, target_lock, Instant::now())
    };
    if let Err(retry_after) = post_permit_throttle {
        return too_many_unlock_attempts(retry_after);
    }

    let verifier_fp = phoenix_core::folder_lock::VerifierFingerprint::from_verifier(&verifier);
    let verified = crate::api::spawn_blocking_with_caller(move || {
        let _permit = argon2_permit;
        DaemonState::verify_folder_password(&verifier, &password)
    })
    .await;
    let matched = match verified {
        Ok(m) => m,
        Err(err) => {
            return ApiError::internal(format!("password verify worker failed: {err}"))
                .into_response();
        }
    };

    if !matched {
        if let Ok(mut limiter) = state.unlock_limiter.lock() {
            limiter.record_failure(caller.session_id, target_lock, Instant::now());
        }
        return ApiError::forbidden("Incorrect folder password").into_response();
    }

    run_json(move || {
        let db = read_db(&state)?;
        let snap = state.folder_lock_snapshot(&db).map_err(storage)?;
        if snap.verifier_fingerprints.get(&target_lock) != Some(&verifier_fp) {
            return Err(ApiError::forbidden("Incorrect folder password"));
        }
        if let Ok(mut limiter) = state.unlock_limiter.lock() {
            limiter.record_success(caller.session_id, target_lock);
        }
        state.record_session_unlock(caller.session_id, target_lock, verifier_fp);
        let locked_set = state
            .locked_folder_set_for(&db, Some(caller.session_id))
            .map_err(storage)?;
        folder_json(db.conn(), folder_id, &locked_set, None)
    })
    .await
}

/// `POST /api/folder/lock` `{folderId | id}` — relocks a previously unlocked folder for this
/// bearer session.
pub async fn folder_lock(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || lock_impl(&state, caller, &body)).await
}
