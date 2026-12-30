//! Tag rename and merge, and tag group create, update and delete.
//!
//! * `POST /api/tag/rename` — `{name, newName}`, or Eagle's `{tags: [{oldName, newName}]}`.
//! * `POST /api/tag/merge` — `{source, target}`, or Eagle's `{operations: [{source, target}]}`.
//! * `GET /api/tag/groups` — every tag group with its tags.
//! * `POST /api/tag/group/create` — `{name, color?, tags?}`.
//! * `POST /api/tag/group/update` — `{groupId | name, newName?, color?, addTags?, removeTags?}`.
//! * `POST /api/tag/group/delete` — `{groupId | name}`; its tags stay, ungrouped.
//!
//! The writes are for the trusted local caller (a paired phone gets `403`) and refuse in
//! Read-Only Mode. Each call is one transaction: one bad entry and nothing changes. Rename and
//! merge use the same SQL as Suzaku Desktop ([`phoenix_db::manage`]); none of this is in the
//! op log, so none of it is undoable through the API.

use std::collections::HashSet;

use axum::{Extension, Json, extract::State, response::Response};
use phoenix_core::{FolderId, ItemId, TagId};
use phoenix_db::manage;
use rusqlite::{OptionalExtension, Transaction};
use serde_json::{Value, json};

use crate::api::{
    ApiError, Caller, FORBID_LOCKED_FOLDER, begin_item_update, current_caller, current_session_id,
    finish_write, handle_trusted_route, hidden_tag_ids_in_conn, json_string_non_empty,
    lock_db_writable, parse_eagle_color_hex, read_db, run_json, snapshot, sql_err, storage,
    tag_touches_locked_items_in_conn, visible_tags,
};
use crate::state::DaemonState;

/// Most entries one rename or merge call may carry.
pub const MAX_TAG_OPS: usize = 1_000;
/// Colour of a group created without one (the same grey `POST /api/tag` uses).
const NEW_GROUP_COLOR: &str = "#8e8e93";
const FORBID_TAG_MANAGE: &str = "Only the local daemon token may manage tags";

fn conflict(message: impl Into<String>) -> ApiError {
    ApiError::new(axum::http::StatusCode::CONFLICT, message)
}

fn required(value: &Value, keys: &[&str]) -> Result<String, ApiError> {
    json_string_non_empty(value, keys, true)?
        .ok_or_else(|| ApiError::bad_request(format!("missing {}", keys[0])))
}

/// The entries of a batch call: `list_key`'s array, or the body itself as one entry.
fn entries<'a>(body: &'a Value, list_key: &str) -> Result<Vec<&'a Value>, ApiError> {
    let list: Vec<&Value> = match body.get(list_key) {
        None | Some(Value::Null) => vec![body],
        Some(Value::Array(list)) => list.iter().collect(),
        Some(_) => {
            return Err(ApiError::bad_request(format!(
                "{list_key} must be an array"
            )));
        }
    };
    if list.is_empty() || list.len() > MAX_TAG_OPS {
        return Err(ApiError::bad_request(format!(
            "A call carries 1 to {MAX_TAG_OPS} entries"
        )));
    }
    Ok(list)
}

/// The tag called `raw`: the exact name, else the one tag matching without case, else (for a
/// number) the tag with that id.
fn find_tag(tx: &Transaction<'_>, raw: &str) -> Result<Option<(TagId, String)>, ApiError> {
    let read = |sql: &str, key: &dyn rusqlite::ToSql| -> Result<Vec<(TagId, String)>, ApiError> {
        let mut stmt = tx.prepare_cached(sql).map_err(sql_err("read tag"))?;
        stmt.query_map([key], |r| Ok((TagId(r.get(0)?), r.get(1)?)))
            .and_then(|rows| rows.collect())
            .map_err(sql_err("read tag"))
    };
    if let [one] = read("SELECT id, name FROM tags WHERE name = ?1", &raw)?.as_slice() {
        return Ok(Some(one.clone()));
    }
    if let [one] = read(
        "SELECT id, name FROM tags WHERE name = ?1 COLLATE NOCASE LIMIT 2",
        &raw,
    )?
    .as_slice()
    {
        return Ok(Some(one.clone()));
    }
    if let Ok(id) = raw.parse::<u32>() {
        return Ok(read("SELECT id, name FROM tags WHERE id = ?1", &id)?
            .into_iter()
            .next());
    }
    Ok(None)
}

fn tag(tx: &Transaction<'_>, raw: &str) -> Result<(TagId, String), ApiError> {
    find_tag(tx, raw)?.ok_or_else(|| ApiError::not_found(format!("tag {raw} not found")))
}

fn visible_tag(
    tx: &Transaction<'_>,
    raw: &str,
    hidden: &HashSet<TagId>,
) -> Result<(TagId, String), ApiError> {
    let found = tag(tx, raw)?;
    if hidden.contains(&found.0) {
        return Err(ApiError::not_found(format!("tag {raw} not found")));
    }
    Ok(found)
}

fn ensure_tag_unlocked(
    tx: &Transaction<'_>,
    tag_id: TagId,
    locked_ids: &[FolderId],
) -> Result<(), ApiError> {
    if tag_touches_locked_items_in_conn(tx, tag_id.0, locked_ids)? {
        return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
    }
    Ok(())
}

/// Runs `write` in one write transaction, computing `locked_ids` and `hidden` tags under the
/// writer lock, refreshes `tags_text` and the modification time of the items it reports, commits
/// and drops the in-memory index (tag names live in it).
fn write_tags<F>(state: &DaemonState, session_id: Option<u64>, write: F) -> Result<Value, ApiError>
where
    F: FnOnce(
        &Transaction<'_>,
        &[FolderId],
        &HashSet<TagId>,
        &mut Vec<ItemId>,
    ) -> Result<Value, ApiError>,
{
    let db = lock_db_writable(state)?;
    let locked_ids = state
        .locked_folder_ids_for(&db, session_id)
        .map_err(storage)?;
    let tx = begin_item_update(&db)?;
    let hidden = hidden_tag_ids_in_conn(&tx, &locked_ids)?;
    let mut touched = Vec::new();
    let reply = write(&tx, &locked_ids, &hidden, &mut touched)?;
    touched.sort_unstable_by_key(|id| id.0);
    touched.dedup();
    phoenix_db::tags::finish_item_edits(&tx, &touched, &touched).map_err(storage)?;
    tx.commit().map_err(sql_err("commit tag change"))?;
    finish_write(state, db)?;
    Ok(reply)
}

fn rename(state: &DaemonState, body: &Value, session_id: Option<u64>) -> Result<Value, ApiError> {
    let list = entries(body, "tags")?;
    let pairs = list
        .iter()
        .map(|entry| {
            Ok((
                required(entry, &["oldName", "name", "id"])?,
                required(entry, &["newName"])?,
            ))
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    write_tags(state, session_id, |tx, locked_ids, hidden, touched| {
        let mut out = Vec::with_capacity(pairs.len());
        for (old, new) in &pairs {
            let (id, _) = visible_tag(tx, old, hidden)?;
            ensure_tag_unlocked(tx, id, locked_ids)?;
            if manage::tag_name_taken(tx, new, id)
                .map_err(storage)?
                .is_some()
            {
                return Err(conflict(format!(
                    "a tag named {new} already exists; merge them with /api/tag/merge"
                )));
            }
            let renamed = manage::rename_tag(tx, id, new).map_err(storage)?;
            out.push(json!({
                "id": id.0, "oldName": renamed.old_name, "newName": new,
                "items": renamed.holders.len(),
            }));
            touched.extend(renamed.holders);
        }
        Ok(json!({"tags": out, "undoable": false}))
    })
}

fn merge(state: &DaemonState, body: &Value, session_id: Option<u64>) -> Result<Value, ApiError> {
    let list = entries(body, "operations")?;
    let pairs = list
        .iter()
        .map(|entry| {
            Ok((
                required(entry, &["source", "from"])?,
                required(entry, &["target", "into"])?,
            ))
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    write_tags(state, session_id, |tx, locked_ids, hidden, touched| {
        let mut out = Vec::with_capacity(pairs.len());
        for (source, target) in &pairs {
            let (from, from_name) = visible_tag(tx, source, hidden)?;
            ensure_tag_unlocked(tx, from, locked_ids)?;
            let (holders, renamed, into_name) = match find_tag(tx, target)? {
                Some((into, _)) if hidden.contains(&into) => {
                    return Err(conflict(format!("tag name {target} is unavailable")));
                }
                Some((into, _)) if into == from => {
                    return Err(ApiError::bad_request(format!(
                        "cannot merge {source} into itself"
                    )));
                }
                Some((into, into_name)) => {
                    ensure_tag_unlocked(tx, into, locked_ids)?;
                    (
                        manage::merge_tag_into(tx, from, into).map_err(storage)?,
                        false,
                        into_name,
                    )
                }
                // As in Eagle: merging into a name no tag has yet renames the source.
                None => (
                    manage::rename_tag(tx, from, target)
                        .map_err(storage)?
                        .holders,
                    true,
                    target.clone(),
                ),
            };
            out.push(json!({
                "source": from_name, "target": into_name, "items": holders.len(),
                "renamed": renamed,
            }));
            touched.extend(holders);
        }
        Ok(json!({"operations": out, "undoable": false}))
    })
}

// ── Tag groups ───────────────────────────────────────────────────────────────────────────

/// The group named `raw` (without regard to case) or with that id.
fn group(conn: &rusqlite::Connection, raw: &str) -> Result<i64, ApiError> {
    let by_name: Option<i64> = conn
        .query_row(
            "SELECT id FROM tag_groups WHERE name = ?1 COLLATE NOCASE",
            [raw],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err("read tag group"))?;
    let by_id = || -> Result<Option<i64>, ApiError> {
        let Ok(id) = raw.parse::<i64>() else {
            return Ok(None);
        };
        conn.query_row("SELECT id FROM tag_groups WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(sql_err("read tag group"))
    };
    match by_name {
        Some(id) => Ok(id),
        None => by_id()?.ok_or_else(|| ApiError::not_found(format!("tag group {raw} not found"))),
    }
}

fn name_taken(conn: &rusqlite::Connection, name: &str, except: i64) -> Result<bool, ApiError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tag_groups WHERE name = ?1 COLLATE NOCASE AND id != ?2)",
        rusqlite::params![name, except],
        |r| r.get(0),
    )
    .map_err(sql_err("read tag group"))
}

fn group_json(
    conn: &rusqlite::Connection,
    id: i64,
    hidden: &HashSet<TagId>,
) -> Result<Value, ApiError> {
    let (name, color): (String, String) = conn
        .query_row(
            "SELECT name, color_hex FROM tag_groups WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sql_err("read tag group"))?;
    let tags: Vec<String> = conn
        .prepare_cached("SELECT id, name FROM tags WHERE group_id = ?1 ORDER BY name")
        .and_then(|mut stmt| {
            stmt.query_map([id], |r| Ok((TagId(r.get(0)?), r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(sql_err("read group tags"))?
        .into_iter()
        .filter(|(tid, _)| !hidden.contains(tid))
        .map(|(_, name)| name)
        .collect();
    Ok(json!({"id": id.to_string(), "name": name, "color": color, "tags": tags}))
}

/// Tag names under `key`; every one must exist, must not be hidden (vault-only), and must not be
/// assigned to items inside locked folders.
fn tag_list(
    tx: &Transaction<'_>,
    body: &Value,
    key: &str,
    locked_ids: &[FolderId],
    hidden: &HashSet<TagId>,
) -> Result<Vec<TagId>, ApiError> {
    let raw = match body.get(key) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err(ApiError::bad_request(format!("{key} must be an array"))),
    };
    if raw.len() > MAX_TAG_OPS {
        return Err(ApiError::bad_request(format!(
            "{key} holds at most {MAX_TAG_OPS} tags"
        )));
    }
    let mut keys = Vec::with_capacity(raw.len());
    for value in raw {
        match value {
            Value::String(name) if !name.trim().is_empty() => keys.push(name.trim().to_string()),
            Value::Number(id) => keys.push(id.to_string()),
            _ => return Err(ApiError::bad_request(format!("{key} holds tag names"))),
        }
    }
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_exact: std::collections::HashMap<String, TagId> =
        std::collections::HashMap::with_capacity(keys.len());
    {
        let names_json = serde_json::to_string(&keys)
            .map_err(|e| ApiError::internal(format!("encode tag names: {e}")))?;
        let mut stmt = tx
            .prepare_cached(
                "SELECT name, id FROM tags WHERE name IN (SELECT value FROM json_each(?1))",
            )
            .map_err(sql_err("read tags"))?;
        let rows = stmt
            .query_map([names_json], |r| {
                Ok((r.get::<_, String>(0)?, TagId(r.get(1)?)))
            })
            .map_err(sql_err("read tags"))?;
        for row in rows {
            let (name, id) = row.map_err(sql_err("read tags"))?;
            by_exact.insert(name, id);
        }
    }
    let mut out = Vec::with_capacity(keys.len());
    for raw_key in &keys {
        let tid = match by_exact.get(raw_key) {
            Some(&id) => {
                if hidden.contains(&id) {
                    return Err(ApiError::not_found(format!("tag {raw_key} not found")));
                }
                id
            }
            None => visible_tag(tx, raw_key, hidden)?.0,
        };
        ensure_tag_unlocked(tx, tid, locked_ids)?;
        out.push(tid);
    }
    Ok(out)
}

/// Runs a group write in one transaction and answers what `write` returns. Group changes touch
/// no item rows; the epoch bump tells clients to read `/api/library/info` again.
fn write_group<F>(state: &DaemonState, session_id: Option<u64>, write: F) -> Result<Value, ApiError>
where
    F: FnOnce(&Transaction<'_>, &[FolderId], &HashSet<TagId>) -> Result<Value, ApiError>,
{
    let db = lock_db_writable(state)?;
    let locked_ids = state
        .locked_folder_ids_for(&db, session_id)
        .map_err(storage)?;
    let tx = begin_item_update(&db)?;
    let hidden = hidden_tag_ids_in_conn(&tx, &locked_ids)?;
    let reply = write(&tx, &locked_ids, &hidden)?;
    tx.commit().map_err(sql_err("commit tag group change"))?;
    finish_write(state, db)?;
    Ok(reply)
}

fn set_group(tx: &Transaction<'_>, tags: &[TagId], group: Option<i64>) -> Result<(), ApiError> {
    if tags.is_empty() {
        return Ok(());
    }
    let ids_json = serde_json::to_string(&tags.iter().map(|id| id.0).collect::<Vec<_>>())
        .map_err(|e| ApiError::internal(format!("encode tag ids: {e}")))?;
    tx.prepare_cached(
        "UPDATE tags SET group_id = ?1 WHERE id IN (SELECT value FROM json_each(?2))",
    )
    .and_then(|mut stmt| stmt.execute(rusqlite::params![group, ids_json]))
    .map_err(sql_err("set tag group"))?;
    Ok(())
}

fn group_create(
    state: &DaemonState,
    body: &Value,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    let name = required(body, &["name", "groupName"])?;
    let color = json_string_non_empty(body, &["color"], true)?
        .map(|raw| parse_eagle_color_hex(&raw, false))
        .transpose()?
        .unwrap_or_else(|| NEW_GROUP_COLOR.to_string());
    write_group(state, session_id, |tx, locked_ids, hidden| {
        if name_taken(tx, &name, -1)? {
            return Err(conflict(format!("a tag group named {name} already exists")));
        }
        let tags = tag_list(tx, body, "tags", locked_ids, hidden)?;
        tx.execute(
            "INSERT INTO tag_groups (name, color_hex, collapsed_by_default) VALUES (?1, ?2, 0)",
            rusqlite::params![name, color],
        )
        .map_err(sql_err("create tag group"))?;
        let id = tx.last_insert_rowid();
        set_group(tx, &tags, Some(id))?;
        group_json(tx, id, hidden)
    })
}

fn ensure_group_unlocked(
    tx: &Transaction<'_>,
    id: i64,
    locked_ids: &[FolderId],
    hidden: &HashSet<TagId>,
) -> Result<(), ApiError> {
    if locked_ids.is_empty() {
        return Ok(());
    }
    let member_ids: Vec<TagId> = tx
        .prepare_cached("SELECT id FROM tags WHERE group_id = ?1")
        .and_then(|mut stmt| {
            stmt.query_map([id], |r| Ok(TagId(r.get(0)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(sql_err("read group member tags"))?;
    for tid in member_ids {
        if hidden.contains(&tid) || tag_touches_locked_items_in_conn(tx, tid.0, locked_ids)? {
            return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
        }
    }
    Ok(())
}

fn group_update(
    state: &DaemonState,
    body: &Value,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    let key = required(body, &["groupId", "id", "name"])?;
    let new_name = json_string_non_empty(body, &["newName"], true)?;
    let color = json_string_non_empty(body, &["color", "newColor"], true)?
        .map(|raw| parse_eagle_color_hex(&raw, false))
        .transpose()?;
    write_group(state, session_id, |tx, locked_ids, hidden| {
        let id = group(tx, &key)?;
        ensure_group_unlocked(tx, id, locked_ids, hidden)?;
        if let Some(name) = &new_name {
            if name_taken(tx, name, id)? {
                return Err(conflict(format!("a tag group named {name} already exists")));
            }
            tx.execute(
                "UPDATE tag_groups SET name = ?1 WHERE id = ?2",
                rusqlite::params![name, id],
            )
            .map_err(sql_err("rename tag group"))?;
        }
        if let Some(color) = &color {
            tx.execute(
                "UPDATE tag_groups SET color_hex = ?1 WHERE id = ?2",
                rusqlite::params![color, id],
            )
            .map_err(sql_err("recolour tag group"))?;
        }
        let add = tag_list(tx, body, "addTags", locked_ids, hidden)?;
        set_group(tx, &add, Some(id))?;
        let remove = tag_list(tx, body, "removeTags", locked_ids, hidden)?;
        if !remove.is_empty() {
            let ids_json = serde_json::to_string(&remove.iter().map(|t| t.0).collect::<Vec<_>>())
                .map_err(|e| ApiError::internal(format!("encode tag ids: {e}")))?;
            tx.prepare_cached(
                "UPDATE tags SET group_id = NULL WHERE group_id = ?1 AND id IN (SELECT value FROM json_each(?2))",
            )
            .and_then(|mut stmt| stmt.execute(rusqlite::params![id, ids_json]))
            .map_err(sql_err("ungroup tag"))?;
        }
        group_json(tx, id, hidden)
    })
}

fn group_delete(
    state: &DaemonState,
    body: &Value,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    let key = required(body, &["groupId", "id", "name"])?;
    write_group(state, session_id, |tx, locked_ids, hidden| {
        let id = group(tx, &key)?;
        ensure_group_unlocked(tx, id, locked_ids, hidden)?;
        let name: String = tx
            .query_row("SELECT name FROM tag_groups WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .map_err(sql_err("read tag group"))?;
        let ungrouped = tx
            .execute("UPDATE tags SET group_id = NULL WHERE group_id = ?1", [id])
            .map_err(sql_err("ungroup tags"))?;
        tx.execute("DELETE FROM tag_groups WHERE id = ?1", [id])
            .map_err(sql_err("delete tag group"))?;
        Ok(json!({"deleted": name, "ungroupedTags": ungrouped, "undoable": false}))
    })
}

fn group_list(state: &DaemonState) -> Result<Value, ApiError> {
    let db = read_db(state)?;
    let caller = current_caller();
    let session_id = if caller.is_browser_extension {
        None
    } else {
        current_session_id()
    };
    let locked_ids = state
        .locked_folder_ids_for(&db, session_id)
        .map_err(storage)?;
    let _view = snapshot(&db)?;
    let conn = db.conn();
    let groups: Vec<(i64, String, String)> = conn
        .prepare("SELECT id, name, color_hex FROM tag_groups ORDER BY id")
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(sql_err("read tag groups"))?;
    let mut tags_by_group: std::collections::HashMap<i64, Vec<String>> =
        std::collections::HashMap::with_capacity(groups.len());
    for tag in visible_tags(&db, &locked_ids)? {
        if let Some(gid) = tag.group_id {
            tags_by_group
                .entry(i64::from(gid.0))
                .or_default()
                .push(tag.name);
        }
    }
    for tags in tags_by_group.values_mut() {
        tags.sort();
    }
    Ok(Value::Array(
        groups
            .into_iter()
            .map(|(id, name, color)| {
                let tags = tags_by_group.remove(&id).unwrap_or_default();
                json!({"id": id.to_string(), "name": name, "color": color, "tags": tags})
            })
            .collect(),
    ))
}

/// The tag write behind `route` (`rename`, `merge`, `group/create`, `group/update`,
/// `group/delete`), using the current HTTP caller's session.
pub(crate) fn run(state: &DaemonState, route: &str, body: &Value) -> Result<Value, ApiError> {
    run_for_session(state, route, body, current_session_id())
}

/// [`run`] with an explicit unlock session (`None` for MCP).
pub(crate) fn run_for_session(
    state: &DaemonState,
    route: &str,
    body: &Value,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    match route {
        "rename" => rename(state, body, session_id),
        "merge" => merge(state, body, session_id),
        "group/create" => group_create(state, body, session_id),
        "group/update" => group_update(state, body, session_id),
        "group/delete" => group_delete(state, body, session_id),
        other => Err(ApiError::not_found(format!("no tag route {other}"))),
    }
}

/// `POST /api/tag/rename`.
pub async fn tag_rename(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_TAG_MANAGE, "rename", body, run).await
}

/// `POST /api/tag/merge`.
pub async fn tag_merge(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_TAG_MANAGE, "merge", body, run).await
}

/// `POST /api/tag/group/create`.
pub async fn tag_group_create(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_TAG_MANAGE, "group/create", body, run).await
}

/// `POST /api/tag/group/update`.
pub async fn tag_group_update(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_TAG_MANAGE, "group/update", body, run).await
}

/// `POST /api/tag/group/delete`.
pub async fn tag_group_delete(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    handle_trusted_route(state, caller, FORBID_TAG_MANAGE, "group/delete", body, run).await
}

/// `GET /api/tag/groups`: every tag group with its tags (any authenticated caller).
pub async fn tag_groups(State(state): State<DaemonState>) -> Response {
    run_json(move || group_list(&state)).await
}
