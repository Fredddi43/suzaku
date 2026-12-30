//! Item comments over HTTP and MCP: notes on a region of an image, a moment of a video, or the
//! whole item. The shapes follow Eagle's plugin API (`addComment`, `updateComment`,
//! `removeComment`) and its stored comment object (`annotation`, `x`/`y`/`width`/`height` in
//! source-image pixels, `duration` in seconds, `lastModified`), plus a `kind`.
//!
//! * `GET /api/item/comments?id=` — the item's comments in order.
//! * `POST /api/item/comment/add` `{itemId, annotation, kind?, x?, y?, width?, height?, duration?}`
//! * `POST /api/item/comment/update` `{itemId, commentId, annotation?, kind?, ...geometry}`
//! * `POST /api/item/comment/remove` `{itemId, commentId}`
//!
//! Every write is a one-op change set applied through [`DaemonState::apply_change_set`], so it
//! lands in the op log, can be undone (`POST /api/changeset/undo`), and is queued for Sync to
//! Eagle. A paired phone may write comments; its change sets carry the phone's actor so it may
//! undo them itself.

use std::collections::HashMap;

use axum::{
    Extension, Json,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, header},
    response::Response,
};
use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, CommentAnchor, ItemComment, ItemId,
    comment::validate_comment_id,
};
use phoenix_db::{PhoenixDb, comments};
use phoenix_protocol::RpcResponse;
use serde_json::{Map, Value, json};

use crate::api::{
    ApiError, Caller, ConditionalJson, etag_list_matches, now_ms, read_db, require_writable,
    resolve_item_id, run_conditional_json, run_json, snapshot, storage,
};
use crate::assistant::{MOBILE_ASSISTANT_ACTOR, new_change_set_id};
use crate::state::DaemonState;

/// Actor stamped on comment change sets from the trusted local caller.
pub const API_ACTOR: &str = "api";

/// The JSON form of a comment: Eagle's object plus `kind`, `itemId` and `createdAt`.
pub fn comment_json(comment: &ItemComment) -> Value {
    let mut value = comments::to_eagle_value(comment);
    if let Value::Object(map) = &mut value {
        map.insert("kind".into(), json!(comment.anchor.kind_str()));
        map.insert("itemId".into(), json!(comment.item_id.0));
        map.insert("createdAt".into(), json!(comment.created_at_ms));
    }
    value
}

/// The anchor a request describes, or `None` when it names neither a kind nor any geometry.
///
/// Without `kind`, four region numbers make a region and `duration` (or `seconds`) a timestamp,
/// as in Eagle's stored objects. A partial rectangle is refused rather than guessed.
pub fn parse_anchor(body: &Map<String, Value>) -> Result<Option<CommentAnchor>, String> {
    let number = |key: &str| -> Result<Option<f64>, String> {
        match body.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_f64()
                .map(Some)
                .ok_or_else(|| format!("`{key}` must be a number")),
        }
    };
    let region = [
        number("x")?,
        number("y")?,
        number("width")?,
        number("height")?,
    ];
    let seconds = match number("duration")? {
        Some(value) => Some(value),
        None => number("seconds")?,
    };
    let kind = match body.get("kind") {
        None | Some(Value::Null) => None,
        Some(Value::String(kind)) => Some(kind.as_str()),
        Some(_) => return Err("`kind` must be `item`, `region` or `time`".into()),
    };
    let has_region = region.iter().any(Option::is_some);
    let full_region = || match region {
        [Some(x), Some(y), Some(width), Some(height)] => Ok(CommentAnchor::Region {
            x,
            y,
            width,
            height,
        }),
        _ => Err("a region comment needs `x`, `y`, `width` and `height`".to_string()),
    };
    let anchor = match kind {
        Some("item") => {
            if has_region || seconds.is_some() {
                return Err("an item comment takes no region or time".into());
            }
            CommentAnchor::Item
        }
        Some("region") => {
            if seconds.is_some() {
                return Err("a region comment takes no time".into());
            }
            full_region()?
        }
        Some("time") => {
            if has_region {
                return Err("a time comment takes no region".into());
            }
            CommentAnchor::Time {
                seconds: seconds.ok_or("a time comment needs `duration` in seconds")?,
            }
        }
        Some(_) => return Err("`kind` must be `item`, `region` or `time`".into()),
        None if has_region && seconds.is_some() => {
            return Err("a comment is either a region or a time, not both".into());
        }
        None if has_region => full_region()?,
        None => match seconds {
            Some(seconds) => CommentAnchor::Time { seconds },
            None => return Ok(None),
        },
    };
    anchor.validate().map_err(|error| error.to_string())?;
    Ok(Some(anchor))
}

fn annotation(body: &Map<String, Value>) -> Result<Option<String>, String> {
    match body.get("annotation").or_else(|| body.get("text")) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err("`annotation` must be a string".into()),
    }
}

fn comment_id(body: &Map<String, Value>) -> Result<String, String> {
    let id = body
        .get("commentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or("`commentId` is required")?;
    validate_comment_id(id).map_err(|error| error.to_string())?;
    Ok(id.to_string())
}

/// Applies `op` as a one-op change set and returns its id, verifying folder locks under the
/// writer lock for `session_id`.
fn apply_op_for_session(
    state: &DaemonState,
    actor: &str,
    summary: String,
    op: ChangeOp,
    session_id: Option<u64>,
) -> Result<u64, ApiError> {
    apply_ops_for_session(state, actor, summary, vec![op], session_id)
}

/// Applies `ops` as one change set (one transaction, one undo step) and returns its id,
/// re-verifying folder locks for the current HTTP/caller session under the writer lock.
pub(crate) fn apply_ops(
    state: &DaemonState,
    actor: &str,
    summary: String,
    ops: Vec<ChangeOp>,
) -> Result<u64, ApiError> {
    apply_ops_for_session(state, actor, summary, ops, crate::api::current_session_id())
}

/// Applies `ops` as one guarded change set under the writer lock, rejecting locked items/folders
/// for `session_id` with zero TOCTOU window.
pub(crate) fn apply_ops_for_session(
    state: &DaemonState,
    actor: &str,
    summary: String,
    ops: Vec<ChangeOp>,
    session_id: Option<u64>,
) -> Result<u64, ApiError> {
    let id = new_change_set_id();
    let change_set = ChangeSet {
        id: ChangeSetId(id),
        summary,
        actor: actor.to_string(),
        created_at_ms: now_ms(),
        state: ChangeSetState::Proposed,
        ops,
    };
    match state.apply_change_set_guarded(change_set, |db, ops| {
        state.ensure_change_ops_unlocked(db, session_id, ops)
    }) {
        Ok(Some(RpcResponse::ChangeSetApplied { .. })) => Ok(id),
        Ok(_) => Err(ApiError::internal("unexpected change-set response")),
        Err(error) => Err(storage(error)),
    }
}

fn existing_for_session(
    state: &DaemonState,
    item_id: ItemId,
    id: &str,
    session_id: Option<u64>,
) -> Result<ItemComment, ApiError> {
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    crate::api::ensure_item_unlocked(state, &db, session_id, item_id)?;
    comments::get_comment(db.conn(), item_id, id)
        .map_err(storage)?
        .ok_or_else(|| ApiError::not_found(format!("comment {id} not found on item {}", item_id.0)))
}

fn ensure_item_for_session(
    state: &DaemonState,
    item_id: ItemId,
    session_id: Option<u64>,
) -> Result<(), ApiError> {
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    let found: bool = db
        .conn()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
            [i64::from(item_id.0)],
            |row| row.get(0),
        )
        .map_err(|error| ApiError::internal(format!("look up item: {error}")))?;
    if !found {
        return Err(ApiError::not_found(format!("item {} not found", item_id.0)));
    }
    crate::api::ensure_item_unlocked(state, &db, session_id, item_id)?;
    Ok(())
}

fn comments_etag(item_id: ItemId, list: &[ItemComment]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&item_id.0.to_le_bytes());
    hasher.update(&(list.len() as u64).to_le_bytes());
    for comment in list {
        hasher.update(comment.id.as_bytes());
        hasher.update(&[0]);
        hasher.update(&comment.created_at_ms.to_le_bytes());
        hasher.update(&comment.modified_at_ms.to_le_bytes());
        hasher.update(comment.anchor.kind_str().as_bytes());
        match comment.anchor {
            CommentAnchor::Item => {}
            CommentAnchor::Region {
                x,
                y,
                width,
                height,
            } => {
                for n in [x, y, width, height] {
                    hasher.update(&n.to_bits().to_le_bytes());
                }
            }
            CommentAnchor::Time { seconds } => {
                hasher.update(&seconds.to_bits().to_le_bytes());
            }
        }
        hasher.update(&(comment.text.len() as u64).to_le_bytes());
        hasher.update(comment.text.as_bytes());
        if let Some(extra) = &comment.eagle_extra_json {
            hasher.update(&(extra.len() as u64).to_le_bytes());
            hasher.update(extra.as_bytes());
        }
    }
    let digest = hasher.finalize();
    let tag = u64::from_le_bytes(
        digest.as_bytes()[..8]
            .try_into()
            .expect("blake3 digest has at least 8 bytes"),
    );
    format!("W/\"comments-{}-{tag:016x}\"", item_id.0)
}

/// The item's comments, in the order they were made (Eagle's array order).
pub fn list(state: &DaemonState, item_id: ItemId) -> Result<Value, ApiError> {
    list_for_session(state, item_id, crate::api::current_session_id())
}

/// [`list`] with an explicit unlock session (`None` for MCP). Returns uniform `404` when the
/// item is missing or inside a folder locked for `session_id`.
pub fn list_for_session(
    state: &DaemonState,
    item_id: ItemId,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    let raw = item_id.0.to_string();
    let exists: bool = db
        .conn()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
            [i64::from(item_id.0)],
            |r| r.get(0),
        )
        .map_err(|error| ApiError::internal(format!("look up item: {error}")))?;
    if !exists {
        return Err(ApiError::not_found(format!("item {raw} not found")));
    }
    crate::api::ensure_item_visible_or_not_found(state, &db, session_id, item_id, &raw)?;
    let list = comments::list_comments(db.conn(), item_id).map_err(storage)?;
    Ok(json!({
        "itemId": item_id.0,
        "comments": list.iter().map(comment_json).collect::<Vec<_>>(),
    }))
}

/// Adds a comment (an item note when the body names no region or time).
pub fn add(
    state: &DaemonState,
    actor: &str,
    item_id: ItemId,
    body: &Map<String, Value>,
) -> Result<Value, ApiError> {
    add_for_session(
        state,
        actor,
        item_id,
        body,
        crate::api::current_session_id(),
    )
}

/// [`add`] with an explicit unlock session (`None` for MCP), enforcing lock checks both before
/// and inside the guarded write transaction.
pub fn add_for_session(
    state: &DaemonState,
    actor: &str,
    item_id: ItemId,
    body: &Map<String, Value>,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let text = annotation(body)
        .map_err(ApiError::bad_request)?
        .ok_or_else(|| ApiError::bad_request("`annotation` is required"))?;
    let anchor = parse_anchor(body)
        .map_err(ApiError::bad_request)?
        .unwrap_or(CommentAnchor::Item);
    ensure_item_for_session(state, item_id, session_id)?;
    let now = now_ms();
    let comment = ItemComment {
        id: comments::new_comment_id(now),
        item_id,
        anchor,
        text,
        created_at_ms: now,
        modified_at_ms: now,
        eagle_extra_json: None,
    };
    comment
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let change_set_id = apply_op_for_session(
        state,
        actor,
        format!("Comment on item {}", item_id.0),
        ChangeOp::UpsertComment {
            comment: comment.clone(),
        },
        session_id,
    )?;
    Ok(json!({ "comment": comment_json(&comment), "changeSetId": change_set_id }))
}

/// Changes a comment's text and/or anchor; what the body leaves out is kept.
pub fn update(
    state: &DaemonState,
    actor: &str,
    item_id: ItemId,
    body: &Map<String, Value>,
) -> Result<Value, ApiError> {
    update_for_session(
        state,
        actor,
        item_id,
        body,
        crate::api::current_session_id(),
    )
}

/// [`update`] with an explicit unlock session (`None` for MCP).
pub fn update_for_session(
    state: &DaemonState,
    actor: &str,
    item_id: ItemId,
    body: &Map<String, Value>,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let id = comment_id(body).map_err(ApiError::bad_request)?;
    let text = annotation(body).map_err(ApiError::bad_request)?;
    let anchor = parse_anchor(body).map_err(ApiError::bad_request)?;
    if text.is_none() && anchor.is_none() {
        return Err(ApiError::bad_request(
            "nothing to update: send `annotation` and/or a region or time",
        ));
    }
    let mut comment = existing_for_session(state, item_id, &id, session_id)?;
    let previous_text = comment.text.clone();
    if let Some(text) = text {
        comment.text = text;
    }
    if let Some(anchor) = anchor {
        comment.anchor = anchor;
    }
    comment.modified_at_ms = now_ms().max(comment.modified_at_ms);
    comment
        .validate_edit(Some(&previous_text))
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let change_set_id = apply_op_for_session(
        state,
        actor,
        format!("Edit a comment on item {}", item_id.0),
        ChangeOp::UpsertComment {
            comment: comment.clone(),
        },
        session_id,
    )?;
    Ok(json!({ "comment": comment_json(&comment), "changeSetId": change_set_id }))
}

/// Deletes a comment.
pub fn remove(
    state: &DaemonState,
    actor: &str,
    item_id: ItemId,
    body: &Map<String, Value>,
) -> Result<Value, ApiError> {
    remove_for_session(
        state,
        actor,
        item_id,
        body,
        crate::api::current_session_id(),
    )
}

/// [`remove`] with an explicit unlock session (`None` for MCP).
pub fn remove_for_session(
    state: &DaemonState,
    actor: &str,
    item_id: ItemId,
    body: &Map<String, Value>,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let id = comment_id(body).map_err(ApiError::bad_request)?;
    existing_for_session(state, item_id, &id, session_id)?;
    let change_set_id = apply_op_for_session(
        state,
        actor,
        format!("Remove a comment from item {}", item_id.0),
        ChangeOp::DeleteComment {
            item_id,
            comment_id: id.clone(),
        },
        session_id,
    )?;
    Ok(json!({ "removed": id, "changeSetId": change_set_id }))
}

pub(crate) fn caller_actor(caller: Caller) -> &'static str {
    if caller.trusted {
        API_ACTOR
    } else {
        MOBILE_ASSISTANT_ACTOR
    }
}

fn resolve_for_read_in_db(
    state: &DaemonState,
    db: &PhoenixDb,
    raw: Option<&str>,
) -> Result<ItemId, ApiError> {
    let raw = raw.ok_or_else(|| ApiError::bad_request("`itemId` is required"))?;
    let item_id = resolve_item_id(db, raw)?
        .map(ItemId)
        .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
    crate::api::ensure_item_visible_or_not_found(
        state,
        db,
        crate::api::current_session_id(),
        item_id,
        raw,
    )?;
    Ok(item_id)
}

fn resolve_in_db(
    state: &DaemonState,
    db: &PhoenixDb,
    raw: Option<&str>,
) -> Result<ItemId, ApiError> {
    let raw = raw.ok_or_else(|| ApiError::bad_request("`itemId` is required"))?;
    let item_id = resolve_item_id(db, raw)?
        .map(ItemId)
        .ok_or_else(|| ApiError::not_found(format!("item {raw} not found")))?;
    crate::api::ensure_item_unlocked(state, db, crate::api::current_session_id(), item_id)?;
    Ok(item_id)
}

fn resolve(state: &DaemonState, raw: Option<String>) -> Result<ItemId, ApiError> {
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    resolve_in_db(state, &db, raw.as_deref())
}

fn body_item_id(body: &Value) -> Option<String> {
    match body.get("itemId") {
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => None,
    }
}

fn body_object(body: &Value) -> Result<&Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| ApiError::bad_request("the body must be a JSON object"))
}

/// `GET /api/item/comments?id=`
pub async fn item_comments(
    State(state): State<DaemonState>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let if_none_match: Vec<HeaderValue> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    run_conditional_json(move || {
        let db = read_db(&state)?;
        let _view = snapshot(&db)?;
        let item_id = resolve_for_read_in_db(&state, &db, params.get("id").map(String::as_str))?;
        let list = comments::list_comments(db.conn(), item_id).map_err(storage)?;
        let etag = comments_etag(item_id, &list);
        if etag_list_matches(&if_none_match, &etag) {
            return Ok(ConditionalJson::NotModified { etag });
        }
        let data = json!({
            "itemId": item_id.0,
            "comments": list.iter().map(comment_json).collect::<Vec<_>>(),
        });
        Ok(ConditionalJson::Ok { etag, data })
    })
    .await
}

/// `POST /api/item/comment/add`
pub async fn comment_add(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        let map = body_object(&body)?;
        let item_id = resolve(&state, body_item_id(&body))?;
        add(&state, caller_actor(caller), item_id, map)
    })
    .await
}

/// `POST /api/item/comment/update`
pub async fn comment_update(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        let map = body_object(&body)?;
        let item_id = resolve(&state, body_item_id(&body))?;
        update(&state, caller_actor(caller), item_id, map)
    })
    .await
}

/// `POST /api/item/comment/remove`
pub async fn comment_remove(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        let map = body_object(&body)?;
        let item_id = resolve(&state, body_item_id(&body))?;
        remove(&state, caller_actor(caller), item_id, map)
    })
    .await
}

/// Maps a storage error from the comment layer for callers outside HTTP (MCP).
pub fn error_code(error: &ApiError) -> &'static str {
    match error.status.as_u16() {
        400 => "invalid_input",
        403 => "forbidden",
        404 => "not_found",
        409 => "conflict",
        423 => "read_only",
        503 => "busy",
        _ => "internal",
    }
}
