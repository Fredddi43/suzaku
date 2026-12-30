//! Moodboard / Canvas HTTP API: list, save (create/update), and delete.
//!
//! * `GET /api/board/list` — returns all moodboards from `<data_dir>/boards.json`, redacting any
//!   [`BoardItem`] referencing an item in a currently password-locked folder.
//! * `POST /api/board/save` — creates or updates a moodboard atomically (authenticated, respects
//!   Read-Only Mode `423`, validates bounds/floats/limits, enforces locked-folder privacy, and
//!   preserves hidden locked items unconditionally).
//! * `POST /api/board/delete` — deletes a moodboard atomically (authenticated, respects
//!   Read-Only Mode `423`, and returns `403 Forbidden` if the board contains any item in a
//!   folder currently locked for the caller's session).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use phoenix_core::board::{
    BoardItem, MAX_BOARDS, Moodboard, is_valid_board_id, load_boards, mutate_boards,
};
use phoenix_core::{ItemId, PhoenixError};
use phoenix_db::PhoenixDb;
use serde_json::{Value, json};

use crate::api::{
    ApiError, FORBID_LOCKED_FOLDER, current_session_id, ensure_items_unlocked,
    json_string_non_empty, now_ms, read_db, require_writable, resolve_item_id_vec, run_json,
    storage,
};
use crate::state::DaemonState;

/// Maximum HTTP request body size for `POST /api/board/save` (2 MiB).
pub(crate) const MAX_BOARD_SAVE_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Maximum HTTP request body size for `POST /api/board/delete` (64 KiB).
pub(crate) const MAX_BOARD_DELETE_BODY_BYTES: usize = 64 * 1024;

const API_BOARD_ID_PREFIX: &str = "board-";
const API_ITEM_ID_PREFIX: &str = "bi-";

fn boards_dir(state: &DaemonState) -> Option<&Path> {
    state.uploads_parent()
}

fn map_board_err(err: PhoenixError) -> ApiError {
    match err {
        PhoenixError::InvalidInput(msg) => ApiError::bad_request(msg),
        other => storage(other),
    }
}

/// Returns the set of raw `BoardItem::item_id` references across `refs` that currently belong to
/// a folder locked for `session_id`.
fn locked_item_refs(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    refs: &[String],
) -> Result<HashSet<String>, ApiError> {
    if refs.is_empty() {
        return Ok(HashSet::new());
    }
    if state
        .locked_folder_ids_for(db, session_id)
        .map_err(storage)?
        .is_empty()
    {
        return Ok(HashSet::new());
    }
    let mut unique_refs: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for raw in refs {
        if seen.insert(raw.as_str()) {
            unique_refs.push(raw.clone());
        }
    }
    let resolved = resolve_item_id_vec(db, &unique_refs)?;
    let mut item_ids: Vec<ItemId> = Vec::new();
    let mut ref_to_id: HashMap<&str, ItemId> = HashMap::new();
    for (raw, maybe_id) in unique_refs.iter().zip(resolved) {
        if let Some(id) = maybe_id {
            let item_id = ItemId(id);
            item_ids.push(item_id);
            ref_to_id.insert(raw.as_str(), item_id);
        }
    }
    if item_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let locked_ids = state
        .locked_item_ids_among(db, session_id, &item_ids)
        .map_err(storage)?;
    if locked_ids.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(ref_to_id
        .into_iter()
        .filter(|&(_, id)| locked_ids.contains(&id))
        .map(|(raw, _)| raw.to_string())
        .collect())
}

fn redact_boards(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
    boards: &mut [Moodboard],
) -> Result<(), ApiError> {
    let all_refs: Vec<String> = boards
        .iter()
        .flat_map(|b| b.items.iter().map(|i| i.item_id.clone()))
        .collect();
    let locked = locked_item_refs(state, db, session_id, &all_refs)?;
    if !locked.is_empty() {
        for board in boards {
            board.items.retain(|it| !locked.contains(&it.item_id));
        }
    }
    Ok(())
}

fn fresh_board_id(existing: &[Moodboard], stamp: i64) -> String {
    (0u32..)
        .map(|n| format!("{API_BOARD_ID_PREFIX}{stamp:x}-{n}"))
        .find(|candidate| existing.iter().all(|b| b.id != *candidate))
        .expect("an unused board id")
}

fn fresh_placement_id(used: &HashSet<String>, stamp: i64) -> String {
    (0u32..)
        .map(|n| format!("{API_ITEM_ID_PREFIX}{stamp:x}-{n}"))
        .find(|candidate| !used.contains(candidate))
        .expect("an unused placement id")
}

fn parse_board_payload(body: &Value) -> Result<Moodboard, ApiError> {
    let target = match body {
        Value::Object(map) => {
            if let Some(inner) = map.get("board") {
                if !inner.is_object() {
                    return Err(ApiError::bad_request("board must be a JSON object"));
                }
                inner.clone()
            } else {
                body.clone()
            }
        }
        _ => return Err(ApiError::bad_request("request body must be a JSON object")),
    };
    let mut obj = match target {
        Value::Object(map) => map,
        _ => return Err(ApiError::bad_request("board must be a JSON object")),
    };
    if !obj.contains_key("id") || obj.get("id").is_some_and(Value::is_null) {
        obj.insert("id".to_string(), Value::String(String::new()));
    }
    serde_json::from_value::<Moodboard>(Value::Object(obj))
        .map_err(|err| ApiError::bad_request(format!("invalid moodboard payload: {err}")))
}

fn list(state: &DaemonState) -> Result<Value, ApiError> {
    let Some(dir) = boards_dir(state) else {
        return Ok(Value::Array(Vec::new()));
    };
    let mut boards = load_boards(dir).map_err(map_board_err)?;
    if !boards.is_empty() {
        let db = read_db(state)?;
        let session_id = current_session_id();
        redact_boards(state, &db, session_id, &mut boards)?;
    }
    serde_json::to_value(boards)
        .map_err(|err| ApiError::internal(format!("encode moodboards: {err}")))
}

fn parse_expected_updated_at_ms(body: &Value) -> Result<Option<i64>, ApiError> {
    let obj = body
        .as_object()
        .ok_or_else(|| ApiError::bad_request("request body must be a JSON object"))?;
    let nested = obj.get("board").and_then(Value::as_object);
    let lookup_in = |map: &serde_json::Map<String, Value>,
                     key: &str|
     -> Result<Option<i64>, ApiError> {
        match map.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => n.as_i64().filter(|&v| v >= 0).map(Some).ok_or_else(|| {
                ApiError::bad_request(format!("{key} must be a non-negative integer"))
            }),
            Some(_) => Err(ApiError::bad_request(format!("{key} must be an integer"))),
        }
    };
    const KEYS: [&str; 4] = [
        "expectedUpdatedAtMs",
        "expected_updated_at_ms",
        "baseUpdatedAtMs",
        "base_updated_at_ms",
    ];
    let mut found: Option<i64> = None;
    for map in std::iter::once(obj).chain(nested) {
        for key in KEYS {
            if let Some(val) = lookup_in(map, key)? {
                if let Some(prev) = found
                    && prev != val
                {
                    return Err(ApiError::bad_request(
                        "expectedUpdatedAtMs and baseUpdatedAtMs disagree",
                    ));
                }
                found = Some(val);
            }
        }
    }
    Ok(found)
}

enum SaveOutcome {
    Saved(Value),
    Conflict {
        board_id: String,
        current_updated_at_ms: Option<i64>,
    },
}

fn save(state: &DaemonState, body: &Value) -> Result<SaveOutcome, ApiError> {
    require_writable(state)?;
    let Some(dir) = boards_dir(state) else {
        return Err(ApiError::bad_request(
            "no data directory configured for moodboards",
        ));
    };
    let expected_updated_at_ms = parse_expected_updated_at_ms(body)?;
    let mut incoming = parse_board_payload(body)?;
    incoming.name = incoming.name.trim().to_string();
    let incoming_id = incoming.id.trim().to_string();
    if !incoming_id.is_empty() && !is_valid_board_id(&incoming_id) {
        return Err(ApiError::bad_request(format!(
            "invalid board id `{incoming_id}`"
        )));
    }
    // Validate board/item limits, floats, IDs, and strings BEFORE running any SQLite `json_each`.
    {
        let mut precheck = incoming.clone();
        if precheck.id.trim().is_empty() {
            precheck.id = "pending-id".to_string();
        } else {
            precheck.id = incoming_id.clone();
        }
        precheck.validate().map_err(map_board_err)?;
    }

    let session_id = current_session_id();

    // Refuse explicit references to items in currently locked folders, then release the reader DB
    // before acquiring the cross-process boards lock and syncing disk.
    if !incoming.items.is_empty() {
        let db = read_db(state)?;
        let incoming_refs: Vec<String> = incoming.items.iter().map(|i| i.item_id.clone()).collect();
        let resolved = resolve_item_id_vec(&db, &incoming_refs)?;
        let resolved_ids: Vec<ItemId> = resolved.into_iter().flatten().map(ItemId).collect();
        ensure_items_unlocked(state, &db, session_id, &resolved_ids)?;
    }

    let _guard = state
        .board_write_lock
        .lock()
        .map_err(|_| ApiError::internal("board write lock poisoned"))?;
    let now = now_ms();

    let mut api_err: Option<ApiError> = None;
    let mut conflict: Option<(String, Option<i64>)> = None;
    let saved_result = mutate_boards(dir, |boards| {
        let mut board_incoming = incoming.clone();
        if incoming_id.is_empty() {
            board_incoming.id = fresh_board_id(boards, now);
        } else {
            board_incoming.id = incoming_id.clone();
        }
        board_incoming.updated_at_ms = now;

        let existing_index = boards.iter().position(|b| b.id == board_incoming.id);
        let mut preserved_locked: Vec<BoardItem> = Vec::new();
        if let Some(idx) = existing_index {
            let existing = &boards[idx];
            if let Some(expected) = expected_updated_at_ms
                && existing.updated_at_ms != expected
            {
                conflict = Some((existing.id.clone(), Some(existing.updated_at_ms)));
                return Err(PhoenixError::InvalidInput("board conflict".into()));
            }
            // Guarantee strictly monotonic `updated_at_ms` across rapid successive saves so
            // optimistic concurrency tokens always advance.
            board_incoming.updated_at_ms = now.max(existing.updated_at_ms.saturating_add(1));
            if board_incoming.created_at_ms == 0 {
                board_incoming.created_at_ms = existing.created_at_ms;
            }
            // Preserve EVERY previously stored item hidden by a folder lock unconditionally;
            // drop the reader DB before returning so the durable fsync never holds a SQLite handle.
            if !existing.items.is_empty() {
                let locked_refs = {
                    let db = match read_db(state) {
                        Ok(db) => db,
                        Err(err) => {
                            api_err = Some(err);
                            return Err(PhoenixError::Storage("read db".into()));
                        }
                    };
                    let existing_refs: Vec<String> =
                        existing.items.iter().map(|i| i.item_id.clone()).collect();
                    match locked_item_refs(state, &db, session_id, &existing_refs) {
                        Ok(refs) => refs,
                        Err(err) => {
                            api_err = Some(err);
                            return Err(PhoenixError::Storage("check locked items".into()));
                        }
                    }
                };
                if !locked_refs.is_empty() {
                    for item in &existing.items {
                        if locked_refs.contains(&item.item_id) {
                            preserved_locked.push(item.clone());
                        }
                    }
                }
            }
        } else {
            if let Some(expected) = expected_updated_at_ms
                && expected > 0
            {
                conflict = Some((board_incoming.id.clone(), None));
                return Err(PhoenixError::InvalidInput(
                    "board deleted concurrently".into(),
                ));
            }
            if boards.len() >= MAX_BOARDS {
                api_err = Some(ApiError::bad_request(format!(
                    "moodboard limit ({MAX_BOARDS}) reached"
                )));
                return Err(PhoenixError::InvalidInput("board limit reached".into()));
            }
            if board_incoming.created_at_ms == 0 {
                board_incoming.created_at_ms = now;
            }
        }

        // If an incoming public placement ID collides with a preserved locked item's placement ID,
        // remap the incoming item to a fresh ID so the locked item is never dropped or overwritten.
        if !preserved_locked.is_empty() {
            let locked_ids: HashSet<String> =
                preserved_locked.iter().map(|i| i.id.clone()).collect();
            let mut used_ids: HashSet<String> = locked_ids.clone();
            for item in &board_incoming.items {
                used_ids.insert(item.id.clone());
            }
            for item in &mut board_incoming.items {
                if locked_ids.contains(&item.id) {
                    let remapped = fresh_placement_id(&used_ids, now);
                    used_ids.insert(remapped.clone());
                    item.id = remapped;
                }
            }
        }

        let mut to_store = board_incoming.clone();
        to_store.items.extend(preserved_locked);
        to_store.validate()?;

        match existing_index {
            Some(idx) => boards[idx] = to_store,
            None => boards.push(to_store),
        }

        // Return only the visible saved board (never leaking preserved locked items).
        Ok(board_incoming)
    });

    if let Some((board_id, current_updated_at_ms)) = conflict {
        return Ok(SaveOutcome::Conflict {
            board_id,
            current_updated_at_ms,
        });
    }
    if let Some(err) = api_err {
        return Err(err);
    }
    let response_board = saved_result.map_err(map_board_err)?;
    Ok(SaveOutcome::Saved(json!({ "board": response_board })))
}

fn delete(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    require_writable(state)?;
    let Some(dir) = boards_dir(state) else {
        return Err(ApiError::bad_request(
            "no data directory configured for moodboards",
        ));
    };
    let id = json_string_non_empty(body, &["id"], false)?
        .ok_or_else(|| ApiError::bad_request("missing id"))?;

    let session_id = current_session_id();
    let _guard = state
        .board_write_lock
        .lock()
        .map_err(|_| ApiError::internal("board write lock poisoned"))?;

    let mut api_err: Option<ApiError> = None;
    let deleted_result = mutate_boards(dir, |boards| {
        let Some(index) = boards.iter().position(|b| b.id == id) else {
            api_err = Some(ApiError::not_found(format!("moodboard {id} not found")));
            return Err(PhoenixError::InvalidInput("not found".into()));
        };
        if !boards[index].items.is_empty() {
            let locked_refs = {
                let db = match read_db(state) {
                    Ok(db) => db,
                    Err(err) => {
                        api_err = Some(err);
                        return Err(PhoenixError::Storage("read db".into()));
                    }
                };
                let refs: Vec<String> = boards[index]
                    .items
                    .iter()
                    .map(|i| i.item_id.clone())
                    .collect();
                match locked_item_refs(state, &db, session_id, &refs) {
                    Ok(refs) => refs,
                    Err(err) => {
                        api_err = Some(err);
                        return Err(PhoenixError::Storage("check locked items".into()));
                    }
                }
            };
            if !locked_refs.is_empty() {
                api_err = Some(ApiError::forbidden(FORBID_LOCKED_FOLDER));
                return Err(PhoenixError::InvalidInput("locked folder".into()));
            }
        }
        Ok(boards.remove(index))
    });

    if let Some(err) = api_err {
        return Err(err);
    }
    let removed = deleted_result.map_err(map_board_err)?;
    Ok(json!({ "deleted": removed, "undoable": false }))
}

/// `GET /api/board/list` — list moodboards (redacting locked-folder items).
pub async fn board_list(State(state): State<DaemonState>) -> Response {
    run_json(move || list(&state)).await
}

/// `POST /api/board/save` — create or update a moodboard. Supports optional
/// `expectedUpdatedAtMs` / `baseUpdatedAtMs` optimistic concurrency check, returning `409 Conflict`
/// with the current board's `updatedAtMs` when another edit landed concurrently.
pub async fn board_save(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    match crate::api::spawn_blocking_with_caller(move || save(&state, &body)).await {
        Ok(Ok(SaveOutcome::Saved(data))) => crate::api::success(data).into_response(),
        Ok(Ok(SaveOutcome::Conflict {
            board_id,
            current_updated_at_ms,
        })) => (
            StatusCode::CONFLICT,
            Json(json!({
                "status": "error",
                "error": "moodboard was modified concurrently",
                "updatedAtMs": current_updated_at_ms,
                "data": {
                    "conflict": true,
                    "boardId": board_id,
                    "updatedAtMs": current_updated_at_ms,
                },
            })),
        )
            .into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => ApiError::internal(format!("api worker failed: {error}")).into_response(),
    }
}

/// `POST /api/board/delete` — delete a moodboard by id.
pub async fn board_delete(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || delete(&state, &body)).await
}
