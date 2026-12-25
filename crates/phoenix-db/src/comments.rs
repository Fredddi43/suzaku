//! Item comments (`item_comments`, schema v18): notes pinned to an image region, a media
//! timestamp or the whole item, mirroring Eagle's per-item `comments`.
//!
//! - **Suzaku edits** ([`upsert_comment`], [`delete_comment`]) stamp the comment
//!   (`suzaku_edit_ms`) or leave a tombstone for a deleted one (`item_comment_tombstones`), mark
//!   the item with [`EDIT_COMMENTS`] in `items.suzaku_edited` and queue it for "Sync to Eagle"
//!   (`eagle_dirty`).
//! - **Eagle import** goes through the item writer: an `eagle_extra_json` carrying `comments`
//!   is split ([`split_eagle_comments`]); the comments land here and the key leaves the stored
//!   JSON, so nothing is kept twice. The merge is per comment ([`replace_from_eagle`]): Eagle's
//!   comments are taken except those Suzaku changed or deleted and has not synced yet.
//! - **Sync to Eagle** starts from Eagle's current array and applies only Suzaku's pending
//!   changes ([`merge_into_eagle`]), then clears them ([`clear_synced`]).
//! - **Eagle export** turns rows back into Eagle's objects ([`to_eagle_value`]), keeping the
//!   comment keys Suzaku does not model.
//! - **Search** ([`search_item_ids`]) uses the `item_comments_fts` trigram index.

use std::collections::HashMap;

use phoenix_core::comment::{CommentAnchor, ItemComment, validate_comment_id};
use phoenix_core::{ItemId, PhoenixError, Result, eagle_style_id};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

/// `items.suzaku_edited` bit: Suzaku changed this item's comments, so the Eagle sync keeps them.
pub const EDIT_COMMENTS: i64 = 64;

/// The Eagle comment keys Suzaku models; every other key is kept in `eagle_extra_json`.
const EAGLE_KEYS: &[&str] = &[
    "id",
    "x",
    "y",
    "width",
    "height",
    "duration",
    "annotation",
    "lastModified",
];

const SELECT_COLUMNS: &str = "item_id, comment_id, kind, x, y, width, height, at_seconds, body,
                              created_at_ms, modified_at_ms, eagle_extra_json";

fn storage(context: &'static str) -> impl Fn(rusqlite::Error) -> PhoenixError {
    move |e| PhoenixError::Storage(format!("{context}: {e}"))
}

fn row_to_comment(r: &rusqlite::Row<'_>) -> rusqlite::Result<ItemComment> {
    let kind: String = r.get(2)?;
    let anchor = match kind.as_str() {
        "region" => CommentAnchor::Region {
            x: r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
            y: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
            width: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
            height: r.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
        },
        "time" => CommentAnchor::Time {
            seconds: r.get::<_, Option<f64>>(7)?.unwrap_or(0.0),
        },
        _ => CommentAnchor::Item,
    };
    Ok(ItemComment {
        item_id: ItemId(r.get::<_, u32>(0)?),
        id: r.get(1)?,
        anchor,
        text: r.get(8)?,
        created_at_ms: r.get(9)?,
        modified_at_ms: r.get(10)?,
        eagle_extra_json: r.get(11)?,
    })
}

/// The item's comments in the order they were added (Eagle's array order for imported ones),
/// which an export keeps.
pub fn list_comments(conn: &Connection, item_id: ItemId) -> Result<Vec<ItemComment>> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {SELECT_COLUMNS} FROM item_comments WHERE item_id = ?1
             ORDER BY id"
        ))
        .map_err(storage("prepare item comments"))?;
    let rows = stmt
        .query_map([item_id.0 as i64], row_to_comment)
        .map_err(storage("query item comments"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage("read item comments"))
}

/// Comments of many items at once (export, sync), keyed by item. Items without comments are
/// absent from the map.
pub fn comments_for_items(
    conn: &Connection,
    item_ids: &[ItemId],
) -> Result<HashMap<ItemId, Vec<ItemComment>>> {
    let mut out: HashMap<ItemId, Vec<ItemComment>> = HashMap::new();
    if item_ids.is_empty() || !table_exists(conn)? {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {SELECT_COLUMNS} FROM item_comments
             WHERE item_id IN (SELECT value FROM json_each(?1))
             ORDER BY item_id, id"
        ))
        .map_err(storage("prepare comments for items"))?;
    for chunk in item_ids.chunks(10_000) {
        let ids = serde_json::to_string(&chunk.iter().map(|i| i.0).collect::<Vec<_>>())
            .map_err(|e| PhoenixError::Storage(format!("encode item ids: {e}")))?;
        let rows = stmt
            .query_map([ids], row_to_comment)
            .map_err(storage("query comments for items"))?;
        for row in rows {
            let comment = row.map_err(storage("read comments for items"))?;
            out.entry(comment.item_id).or_default().push(comment);
        }
    }
    Ok(out)
}

/// Every comment in the library, keyed by item (whole-library export).
pub fn all_comments(conn: &Connection) -> Result<HashMap<ItemId, Vec<ItemComment>>> {
    let mut out: HashMap<ItemId, Vec<ItemComment>> = HashMap::new();
    if !table_exists(conn)? {
        return Ok(out);
    }
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SELECT_COLUMNS} FROM item_comments
             ORDER BY item_id, id"
        ))
        .map_err(storage("prepare all comments"))?;
    let rows = stmt
        .query_map([], row_to_comment)
        .map_err(storage("query all comments"))?;
    for row in rows {
        let comment = row.map_err(storage("read all comments"))?;
        out.entry(comment.item_id).or_default().push(comment);
    }
    Ok(out)
}

/// One comment of one item.
pub fn get_comment(
    conn: &Connection,
    item_id: ItemId,
    comment_id: &str,
) -> Result<Option<ItemComment>> {
    conn.query_row(
        &format!(
            "SELECT {SELECT_COLUMNS} FROM item_comments WHERE item_id = ?1 AND comment_id = ?2"
        ),
        params![item_id.0 as i64, comment_id],
        row_to_comment,
    )
    .optional()
    .map_err(storage("read item comment"))
}

/// Number of comments on the item.
pub fn count_comments(conn: &Connection, item_id: ItemId) -> Result<u32> {
    conn.query_row(
        "SELECT COUNT(*) FROM item_comments WHERE item_id = ?1",
        [item_id.0 as i64],
        |r| r.get(0),
    )
    .map_err(storage("count item comments"))
}

/// A fresh comment id in Eagle's 13-character format.
pub fn new_comment_id(now_ms: i64) -> String {
    let mut entropy = [0u8; 5];
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mixed = blake3::hash(
        format!(
            "{nanos}:{now_ms}:{:?}:{}",
            std::thread::current().id(),
            std::process::id()
        )
        .as_bytes(),
    );
    entropy.copy_from_slice(&mixed.as_bytes()[..5]);
    eagle_style_id(u64::try_from(now_ms).unwrap_or(0), &entropy)
}

/// The ids Suzaku knows the comments of one Eagle `comments` array by, in array order. The
/// import and Sync to Eagle both use it, so they always agree.
///
/// A comment with a usable id keeps it. One without (missing, or not a valid comment id) gets an
/// id hashed from the item and the comment's own content (text, anchor, times, other keys), so
/// it does not change when Eagle adds, removes or reorders other comments. Identical comments
/// are told apart by how many came before, and a generated id never repeats an id already in
/// the array.
pub fn eagle_comment_ids(item_id: ItemId, entries: &[Value]) -> Vec<String> {
    let own = |entry: &Value| {
        entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| validate_comment_id(id).is_ok())
            .map(str::to_owned)
    };
    let mut taken: std::collections::HashSet<String> = entries.iter().filter_map(own).collect();
    let mut occurrences: HashMap<String, usize> = HashMap::new();
    entries
        .iter()
        .map(|entry| {
            if let Some(id) = own(entry) {
                return id;
            }
            // serde_json keeps object keys sorted, so this text is the same however Eagle
            // ordered them.
            let content = serde_json::to_string(entry).unwrap_or_default();
            let seen = occurrences.entry(content.clone()).or_default();
            let occurrence = *seen;
            *seen += 1;
            let mut attempt = 0usize;
            loop {
                let hash = blake3::hash(
                    format!(
                        "eagle-comment:{}:{occurrence}:{attempt}:{content}",
                        item_id.0
                    )
                    .as_bytes(),
                );
                let bytes = hash.as_bytes();
                let mut stamp = [0u8; 8];
                stamp.copy_from_slice(&bytes[..8]);
                let id = eagle_style_id(u64::from_le_bytes(stamp), &bytes[8..13]);
                if taken.insert(id.clone()) {
                    return id;
                }
                attempt += 1;
            }
        })
        .collect()
}

/// Adds the comment, or replaces the item's comment with the same id, as a Suzaku edit (marks
/// [`EDIT_COMMENTS`] and queues the item for "Sync to Eagle"). Returns the comment it replaced.
/// Run it inside the caller's transaction.
pub fn upsert_comment(conn: &Connection, comment: &ItemComment) -> Result<Option<ItemComment>> {
    write_suzaku_comment(conn, comment, true)
}

/// [`upsert_comment`] for a comment put back as it was (Undo, Redo, or a write the caller already
/// checked): the text is not length-checked, since a comment taken from Eagle may be longer.
pub fn restore_comment(conn: &Connection, comment: &ItemComment) -> Result<Option<ItemComment>> {
    write_suzaku_comment(conn, comment, false)
}

fn write_suzaku_comment(
    conn: &Connection,
    comment: &ItemComment,
    check_length: bool,
) -> Result<Option<ItemComment>> {
    comment.validate_shape()?;
    ensure_item(conn, comment.item_id)?;
    let previous = get_comment(conn, comment.item_id, &comment.id)?;
    if check_length {
        // Text the edit leaves as it was is not checked: Eagle's may be longer than the limit.
        comment.validate_edit(previous.as_ref().map(|p| p.text.as_str()))?;
    }
    write_row(conn, comment, Some(now_ms()))?;
    // A comment brought back (an Undo of a delete) is no longer deleted.
    conn.execute(
        "DELETE FROM item_comment_tombstones WHERE item_id = ?1 AND comment_id = ?2",
        params![comment.item_id.0 as i64, comment.id],
    )
    .map_err(storage("clear comment tombstone"))?;
    mark_edited(conn, comment.item_id)?;
    Ok(previous)
}

/// Removes the item's comment `comment_id` as a Suzaku edit. Returns what was removed (`None`
/// when there was no such comment, which changes nothing).
pub fn delete_comment(
    conn: &Connection,
    item_id: ItemId,
    comment_id: &str,
) -> Result<Option<ItemComment>> {
    validate_comment_id(comment_id)?;
    ensure_item(conn, item_id)?;
    let previous = get_comment(conn, item_id, comment_id)?;
    if previous.is_some() {
        conn.execute(
            "DELETE FROM item_comments WHERE item_id = ?1 AND comment_id = ?2",
            params![item_id.0 as i64, comment_id],
        )
        .map_err(storage("delete item comment"))?;
        // Eagle may still have it: remember the deletion until Sync to Eagle has written it.
        conn.execute(
            "INSERT INTO item_comment_tombstones (item_id, comment_id, deleted_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(item_id, comment_id) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms",
            params![item_id.0 as i64, comment_id, now_ms()],
        )
        .map_err(storage("record comment tombstone"))?;
        mark_edited(conn, item_id)?;
    }
    Ok(previous)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Writes one row. `suzaku_edit_ms` is the time of a Suzaku edit, `None` for Eagle's comment.
fn write_row(conn: &Connection, comment: &ItemComment, suzaku_edit_ms: Option<i64>) -> Result<()> {
    let (x, y, width, height, at_seconds) = match comment.anchor {
        CommentAnchor::Item => (None, None, None, None, None),
        CommentAnchor::Region {
            x,
            y,
            width,
            height,
        } => (Some(x), Some(y), Some(width), Some(height), None),
        CommentAnchor::Time { seconds } => (None, None, None, None, Some(seconds)),
    };
    conn.prepare_cached(
        "INSERT INTO item_comments (item_id, comment_id, kind, x, y, width, height, at_seconds,
                                    body, created_at_ms, modified_at_ms, eagle_extra_json,
                                    suzaku_edit_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(item_id, comment_id) DO UPDATE SET
             kind = excluded.kind, x = excluded.x, y = excluded.y, width = excluded.width,
             height = excluded.height, at_seconds = excluded.at_seconds, body = excluded.body,
             created_at_ms = excluded.created_at_ms, modified_at_ms = excluded.modified_at_ms,
             eagle_extra_json = excluded.eagle_extra_json,
             suzaku_edit_ms = excluded.suzaku_edit_ms",
    )
    .and_then(|mut stmt| {
        stmt.execute(params![
            comment.item_id.0 as i64,
            comment.id,
            comment.anchor.kind_str(),
            x,
            y,
            width,
            height,
            at_seconds,
            comment.text,
            comment.created_at_ms,
            comment.modified_at_ms,
            comment.eagle_extra_json,
            suzaku_edit_ms,
        ])
    })
    .map_err(storage("write item comment"))?;
    Ok(())
}

fn ensure_item(conn: &Connection, item_id: ItemId) -> Result<()> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
            [item_id.0 as i64],
            |r| r.get(0),
        )
        .map_err(storage("check item existence"))?;
    if exists {
        Ok(())
    } else {
        Err(PhoenixError::NotFound(format!("item {}", item_id.0)))
    }
}

fn mark_edited(conn: &Connection, item_id: ItemId) -> Result<()> {
    conn.execute(
        "UPDATE items SET suzaku_edited = suzaku_edited | ?2 WHERE id = ?1",
        params![item_id.0 as i64, EDIT_COMMENTS],
    )
    .map_err(storage("mark comments edited"))?;
    let tracked: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'eagle_dirty')",
            [],
            |r| r.get(0),
        )
        .map_err(storage("look for eagle_dirty"))?;
    if tracked {
        conn.execute(
            "INSERT INTO eagle_dirty (item_id, at_ms)
             VALUES (?1, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER))
             ON CONFLICT(item_id) DO NOTHING",
            [item_id.0 as i64],
        )
        .map_err(storage("queue item for sync to Eagle"))?;
    }
    Ok(())
}

fn table_exists(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'item_comments')",
        [],
        |r| r.get(0),
    )
    .map_err(storage("look for item_comments"))
}

/// Ids of items with a comment containing `text`: the trigram index for three or more
/// characters, a `LIKE` scan for shorter text. Trashed items are included; callers filter.
pub fn search_item_ids(conn: &Connection, text: &str) -> Result<Vec<u32>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let (sql, bind) = if text.chars().count() >= 3 {
        (
            "SELECT DISTINCT c.item_id FROM item_comments_fts f
             JOIN item_comments c ON c.id = f.rowid
             WHERE item_comments_fts MATCH ?1",
            fts_phrase(text),
        )
    } else {
        (
            "SELECT DISTINCT item_id FROM item_comments WHERE body LIKE ?1 ESCAPE '\\'",
            like_pattern(text),
        )
    };
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(storage("prepare comment search"))?;
    let rows = stmt
        .query_map([bind], |r| r.get::<_, u32>(0))
        .map_err(storage("query comment search"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage("read comment search"))
}

/// The FTS5 phrase for `text` (quotes doubled).
pub fn fts_phrase(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

/// A `LIKE … ESCAPE '\'` pattern matching `text` anywhere.
pub fn like_pattern(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

/// SQL fragment (a subquery of item ids) matching items whose comments contain the FTS phrase or
/// LIKE pattern bound at `?{param}`, for callers that build SQL search. `like` picks the short-text
/// form ([`like_pattern`]) over the trigram form ([`fts_phrase`]).
pub fn search_subquery(param: usize, like: bool) -> String {
    if like {
        format!("SELECT item_id FROM item_comments WHERE body LIKE ?{param} ESCAPE '\\'")
    } else {
        format!(
            "SELECT c.item_id FROM item_comments_fts f JOIN item_comments c ON c.id = f.rowid
             WHERE item_comments_fts MATCH ?{param}"
        )
    }
}

// ── Eagle format ────────────────────────────────────────────────────────────────────────────

fn number(map: &Map<String, Value>, key: &str) -> Option<f64> {
    match map.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|v| v.is_finite())
}

/// One Eagle comment object as an [`ItemComment`] of `item_id`. A region needs `x`, `y`,
/// `width` and `height`; a timestamp needs `duration`; anything else is a whole-item note.
///
/// The object is taken on its own: without a usable `id` it gets the one [`eagle_comment_ids`]
/// gives it. `None` for a non-object or an invalid anchor (a zero-size
/// region, a negative time). Eagle's text is taken whole, however long: the length limit applies
/// to Suzaku's own edits.
pub fn from_eagle_value(item_id: ItemId, value: &Value, now_ms: i64) -> Option<ItemComment> {
    let id = eagle_comment_ids(item_id, std::slice::from_ref(value)).pop()?;
    eagle_comment_with_id(item_id, value, id, now_ms)
}

/// [`from_eagle_value`] with the id already worked out (by [`eagle_comment_ids`] over the array).
fn eagle_comment_with_id(
    item_id: ItemId,
    value: &Value,
    id: String,
    now_ms: i64,
) -> Option<ItemComment> {
    let map = value.as_object()?;
    let anchor = match (
        number(map, "x"),
        number(map, "y"),
        number(map, "width"),
        number(map, "height"),
        number(map, "duration"),
    ) {
        (Some(x), Some(y), Some(width), Some(height), _) => CommentAnchor::Region {
            x,
            y,
            width,
            height,
        },
        (_, _, _, _, Some(seconds)) => CommentAnchor::Time { seconds },
        _ => CommentAnchor::Item,
    };
    let modified = map
        .get("lastModified")
        .and_then(Value::as_i64)
        .unwrap_or(now_ms);
    let extra: Map<String, Value> = map
        .iter()
        .filter(|(k, _)| !EAGLE_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let text = match map.get("annotation") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let comment = ItemComment {
        id,
        item_id,
        anchor,
        text,
        created_at_ms: modified,
        modified_at_ms: modified,
        eagle_extra_json: (!extra.is_empty())
            .then(|| serde_json::to_string(&extra).ok())
            .flatten(),
    };
    comment.anchor.validate().ok().map(|()| comment)
}

/// The Eagle object for `comment`: its modelled fields plus the keys kept from Eagle.
pub fn to_eagle_value(comment: &ItemComment) -> Value {
    let mut map: Map<String, Value> = comment
        .eagle_extra_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Map<String, Value>>(raw).ok())
        .unwrap_or_default();
    for key in EAGLE_KEYS {
        map.remove(*key);
    }
    map.insert("id".into(), json!(comment.id));
    match comment.anchor {
        CommentAnchor::Item => {}
        CommentAnchor::Region {
            x,
            y,
            width,
            height,
        } => {
            map.insert("x".into(), json_number(x));
            map.insert("y".into(), json_number(y));
            map.insert("width".into(), json_number(width));
            map.insert("height".into(), json_number(height));
        }
        CommentAnchor::Time { seconds } => {
            map.insert("duration".into(), json_number(seconds));
        }
    }
    map.insert("annotation".into(), json!(comment.text));
    map.insert("lastModified".into(), json!(comment.modified_at_ms));
    Value::Object(map)
}

/// Whole numbers are written as JSON integers (as Eagle writes pixel positions), others as floats.
fn json_number(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9.0e15 {
        json!(v as i64)
    } else {
        json!(v)
    }
}

/// The Eagle `comments` array for a list of comments.
pub fn to_eagle_array(comments: &[ItemComment]) -> Value {
    Value::Array(comments.iter().map(to_eagle_value).collect())
}

/// Splits Eagle's `comments` out of an item's `eagle_extra_json`. `None` when the JSON has no
/// `comments` key (or is not an object), so nothing changes; otherwise the JSON without the key
/// (`None` when nothing else is left) and the parsed comments.
pub fn split_eagle_comments(
    extra_json: &str,
    item_id: ItemId,
    now_ms: i64,
) -> Option<(Option<String>, Vec<ItemComment>)> {
    if !extra_json.contains("\"comments\"") {
        return None;
    }
    let mut map: Map<String, Value> = serde_json::from_str(extra_json).ok()?;
    let raw = map.remove("comments")?;
    let mut seen = std::collections::HashSet::new();
    let comments = raw
        .as_array()
        .map(|list| {
            list.iter()
                .zip(eagle_comment_ids(item_id, list))
                .filter_map(|(v, id)| eagle_comment_with_id(item_id, v, id, now_ms))
                // A duplicated id keeps the first occurrence (the table key is unique).
                .filter(|c| seen.insert(c.id.clone()))
                .collect()
        })
        .unwrap_or_default();
    let rest = (!map.is_empty())
        .then(|| serde_json::to_string(&map).ok())
        .flatten();
    Some((rest, comments))
}

/// Takes Eagle's comments for the item, as the import does: not a Suzaku edit (no
/// [`EDIT_COMMENTS`] mark, nothing queued). The merge is per comment: a comment Suzaku changed or
/// deleted and has not yet synced to Eagle stays as Suzaku has it; every other comment follows
/// Eagle (added, changed, or removed when Eagle no longer has it).
pub fn replace_from_eagle(
    conn: &Connection,
    item_id: ItemId,
    comments: &[ItemComment],
) -> Result<()> {
    let id = item_id.0 as i64;
    let ids_of = |sql: &str| -> Result<std::collections::HashSet<String>> {
        let mut stmt = conn
            .prepare_cached(sql)
            .map_err(storage("read comment ids"))?;
        let rows = stmt
            .query_map([id], |r| r.get::<_, String>(0))
            .map_err(storage("read comment ids"))?;
        rows.collect::<rusqlite::Result<_>>()
            .map_err(storage("read comment ids"))
    };
    let pending = ids_of(
        "SELECT comment_id FROM item_comments WHERE item_id = ?1 AND suzaku_edit_ms IS NOT NULL",
    )?;
    let deleted = ids_of("SELECT comment_id FROM item_comment_tombstones WHERE item_id = ?1")?;
    let unedited = ids_of(
        "SELECT comment_id FROM item_comments WHERE item_id = ?1 AND suzaku_edit_ms IS NULL",
    )?;
    let eagle: std::collections::HashSet<&str> = comments.iter().map(|c| c.id.as_str()).collect();
    for gone in unedited.iter().filter(|c| !eagle.contains(c.as_str())) {
        conn.execute(
            "DELETE FROM item_comments WHERE item_id = ?1 AND comment_id = ?2",
            params![id, gone],
        )
        .map_err(storage("remove comment Eagle removed"))?;
    }
    for comment in comments {
        if pending.contains(&comment.id) || deleted.contains(&comment.id) {
            continue;
        }
        write_row(conn, comment, None)?;
    }
    Ok(())
}

/// One item's comment changes not yet written to Eagle: the changed comments (in order) and the
/// ids of deleted ones.
pub type PendingComments = (Vec<ItemComment>, Vec<String>);

/// Suzaku's comment changes for `items` not yet written to Eagle. Empty when the comment tables
/// do not exist.
pub fn pending_for_items(
    conn: &Connection,
    items: &[ItemId],
) -> Result<HashMap<ItemId, PendingComments>> {
    let mut out: HashMap<ItemId, PendingComments> = HashMap::new();
    if items.is_empty() || !table_exists(conn)? {
        return Ok(out);
    }
    for chunk in items.chunks(10_000) {
        let ids: Vec<u32> = chunk.iter().map(|i| i.0).collect();
        let json = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into());
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT {SELECT_COLUMNS} FROM item_comments
                  WHERE suzaku_edit_ms IS NOT NULL
                    AND item_id IN (SELECT value FROM json_each(?1))
                  ORDER BY item_id, id"
            ))
            .map_err(storage("read pending comments"))?;
        let rows = stmt
            .query_map([&json], row_to_comment)
            .map_err(storage("read pending comments"))?;
        for row in rows {
            let comment = row.map_err(storage("read pending comments"))?;
            out.entry(comment.item_id).or_default().0.push(comment);
        }
        let mut stmt = conn
            .prepare_cached(
                "SELECT item_id, comment_id FROM item_comment_tombstones
                  WHERE item_id IN (SELECT value FROM json_each(?1))
                  ORDER BY item_id, comment_id",
            )
            .map_err(storage("read comment tombstones"))?;
        let rows = stmt
            .query_map([&json], |r| {
                Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(storage("read comment tombstones"))?;
        for row in rows {
            let (item, comment_id) = row.map_err(storage("read comment tombstones"))?;
            out.entry(ItemId(item)).or_default().1.push(comment_id);
        }
    }
    Ok(out)
}

/// Eagle's `current` comments array for `item_id` with Suzaku's pending changes applied: deleted
/// ids leave, changed comments replace theirs in place, and new ones are appended. Eagle's other
/// comments (including ones added in Eagle since the last import) stay as they are, except that a
/// comment without a usable id is given the one Suzaku knows it by, so later imports and syncs
/// keep finding it.
pub fn merge_into_eagle(
    item_id: ItemId,
    current: &Value,
    changed: &[ItemComment],
    deleted: &[String],
) -> Value {
    let mut by_id: HashMap<&str, &ItemComment> =
        changed.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut merged = Vec::new();
    let entries = current.as_array().map(Vec::as_slice).unwrap_or_default();
    for (entry, id) in entries.iter().zip(eagle_comment_ids(item_id, entries)) {
        if deleted.contains(&id) {
            continue;
        }
        match by_id.remove(id.as_str()) {
            Some(comment) => merged.push(to_eagle_value(comment)),
            None => {
                let mut entry = entry.clone();
                if let Some(map) = entry.as_object_mut()
                    && map.get("id").and_then(Value::as_str) != Some(id.as_str())
                {
                    map.insert("id".into(), Value::String(id));
                }
                merged.push(entry);
            }
        }
    }
    // Comments Eagle does not have yet, in Suzaku's order.
    merged.extend(
        changed
            .iter()
            .filter(|c| by_id.contains_key(c.id.as_str()))
            .map(to_eagle_value),
    );
    Value::Array(merged)
}

/// After Sync to Eagle wrote these items: their comment changes made before `before_ms` are in
/// Eagle now, so the stamps and tombstones go, and the item's comment bit when nothing is left.
pub fn clear_synced(conn: &Connection, items: &[i64], before_ms: i64) -> Result<()> {
    if items.is_empty() || !table_exists(conn)? {
        return Ok(());
    }
    let items_json = serde_json::to_string(items).unwrap_or_else(|_| "[]".into());
    let items_json = items_json.as_str();
    conn.prepare_cached(
        "UPDATE item_comments SET suzaku_edit_ms = NULL
          WHERE item_id IN (SELECT value FROM json_each(?1)) AND suzaku_edit_ms < ?2",
    )
    .and_then(|mut stmt| stmt.execute(params![items_json, before_ms]))
    .map_err(storage("clear synced comment edits"))?;
    conn.prepare_cached(
        "DELETE FROM item_comment_tombstones
          WHERE item_id IN (SELECT value FROM json_each(?1)) AND deleted_at_ms < ?2",
    )
    .and_then(|mut stmt| stmt.execute(params![items_json, before_ms]))
    .map_err(storage("clear synced comment deletions"))?;
    conn.prepare_cached(
        "UPDATE items SET suzaku_edited = suzaku_edited & ~?2
          WHERE id IN (SELECT value FROM json_each(?1))
            AND suzaku_edited & ?2 != 0
            AND NOT EXISTS (SELECT 1 FROM item_comments c
                             WHERE c.item_id = items.id AND c.suzaku_edit_ms IS NOT NULL)
            AND NOT EXISTS (SELECT 1 FROM item_comment_tombstones t WHERE t.item_id = items.id)",
    )
    .and_then(|mut stmt| stmt.execute(params![items_json, EDIT_COMMENTS]))
    .map_err(storage("clear comment edit mark"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;
    use crate::items::ItemRepository;
    use phoenix_core::{ContentRating, EagleId, Item, MediaKind};

    fn item(id: u32) -> Item {
        Item {
            id: ItemId(id),
            eagle_id: EagleId(format!("ITEM{id:09}")),
            name: format!("item {id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 1,
            width: 400,
            height: 300,
            duration_ms: None,
            created_at_ms: 1,
            modified_at_ms: 1,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: false,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: Vec::new(),
            tags: Vec::new(),
            palettes: Vec::new(),
            eagle_extra_json: None,
        }
    }

    fn region(item_id: u32, id: &str, text: &str) -> ItemComment {
        ItemComment {
            id: id.into(),
            item_id: ItemId(item_id),
            anchor: CommentAnchor::Region {
                x: 10.0,
                y: 20.0,
                width: 30.0,
                height: 40.0,
            },
            text: text.into(),
            created_at_ms: 5,
            modified_at_ms: 6,
            eagle_extra_json: None,
        }
    }

    fn db() -> PhoenixDb {
        let mut db = PhoenixDb::open_in_memory().expect("open");
        db.upsert_items_batch(&[item(1), item(2)]).expect("items");
        db
    }

    fn edited(db: &PhoenixDb, id: u32) -> i64 {
        db.conn()
            .query_row("SELECT suzaku_edited FROM items WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[test]
    fn crud_round_trips_and_marks_the_item_edited() {
        let db = db();
        let conn = db.conn();
        assert_eq!(edited(&db, 1) & EDIT_COMMENTS, 0);
        assert!(
            upsert_comment(conn, &region(1, "A1", "hello"))
                .unwrap()
                .is_none()
        );
        let time = ItemComment {
            anchor: CommentAnchor::Time { seconds: 3.25 },
            ..region(1, "B2", "at three")
        };
        upsert_comment(conn, &time).unwrap();
        let listed = list_comments(conn, ItemId(1)).unwrap();
        assert_eq!(listed, vec![region(1, "A1", "hello"), time.clone()]);
        assert_eq!(edited(&db, 1) & EDIT_COMMENTS, EDIT_COMMENTS);
        assert_eq!(count_comments(conn, ItemId(1)).unwrap(), 2);

        let previous = upsert_comment(conn, &region(1, "A1", "changed"))
            .unwrap()
            .expect("replaced");
        assert_eq!(previous.text, "hello");
        assert_eq!(
            get_comment(conn, ItemId(1), "A1").unwrap().unwrap().text,
            "changed"
        );

        let removed = delete_comment(conn, ItemId(1), "A1")
            .unwrap()
            .expect("removed");
        assert_eq!(removed.text, "changed");
        assert!(delete_comment(conn, ItemId(1), "A1").unwrap().is_none());
        assert_eq!(list_comments(conn, ItemId(1)).unwrap(), vec![time]);
    }

    #[test]
    fn invalid_comments_and_missing_items_are_refused() {
        let db = db();
        let conn = db.conn();
        assert!(matches!(
            upsert_comment(conn, &region(99, "A1", "x")),
            Err(PhoenixError::NotFound(_))
        ));
        let mut bad = region(1, "A1", "x");
        bad.anchor = CommentAnchor::Region {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 5.0,
        };
        assert!(upsert_comment(conn, &bad).is_err());
        assert!(delete_comment(conn, ItemId(1), "no spaces").is_err());
    }

    #[test]
    fn search_finds_comment_text_long_and_short() {
        let db = db();
        let conn = db.conn();
        upsert_comment(conn, &region(1, "A1", "the 白猫 sits here")).unwrap();
        upsert_comment(conn, &region(2, "A1", "nothing to see")).unwrap();
        assert_eq!(search_item_ids(conn, "sits").unwrap(), vec![1]);
        assert_eq!(search_item_ids(conn, "白猫").unwrap(), vec![1]);
        assert_eq!(search_item_ids(conn, "see").unwrap(), vec![2]);
        assert!(search_item_ids(conn, "absent").unwrap().is_empty());
        // Edits and deletes keep the index in step.
        upsert_comment(conn, &region(1, "A1", "moved away")).unwrap();
        assert!(search_item_ids(conn, "sits").unwrap().is_empty());
        delete_comment(conn, ItemId(2), "A1").unwrap();
        assert!(search_item_ids(conn, "see").unwrap().is_empty());
    }

    #[test]
    fn deleting_the_item_deletes_its_comments() {
        let db = db();
        let conn = db.conn();
        upsert_comment(conn, &region(1, "A1", "bye")).unwrap();
        conn.execute("DELETE FROM items WHERE id = 1", []).unwrap();
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM item_comments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
        assert!(search_item_ids(conn, "bye").unwrap().is_empty());
    }

    #[test]
    fn eagle_objects_round_trip_with_unknown_keys() {
        let region_json = json!({
            "id": "LZ2ABCDEFGHIJ", "x": 12, "y": 7.5, "width": 100, "height": 40,
            "annotation": "face", "lastModified": 1_700_000_000_000_i64, "color": "#ff0000"
        });
        let time_json = json!({
            "id": "LZ2ABCDEFGHIK", "duration": 12.25, "annotation": "cut here",
            "lastModified": 1_700_000_000_001_i64
        });
        let r = from_eagle_value(ItemId(4), &region_json, 9).unwrap();
        assert_eq!(
            r.anchor,
            CommentAnchor::Region {
                x: 12.0,
                y: 7.5,
                width: 100.0,
                height: 40.0
            }
        );
        assert_eq!(r.text, "face");
        assert_eq!(r.modified_at_ms, 1_700_000_000_000);
        assert_eq!(to_eagle_value(&r), region_json);
        let t = from_eagle_value(ItemId(4), &time_json, 9).unwrap();
        assert_eq!(t.anchor, CommentAnchor::Time { seconds: 12.25 });
        assert_eq!(to_eagle_value(&t), time_json);

        // A note without an anchor, an id-less one, and invalid ones.
        let note = from_eagle_value(ItemId(4), &json!({"annotation": "x"}), 9).unwrap();
        assert_eq!(note.anchor, CommentAnchor::Item);
        assert_eq!(note.id.len(), 13);
        assert!(
            from_eagle_value(ItemId(4), &json!({"x":1,"y":1,"width":0,"height":1}), 9).is_none()
        );
        assert!(from_eagle_value(ItemId(4), &json!({"duration": -1}), 9).is_none());
        assert!(from_eagle_value(ItemId(4), &json!("text"), 9).is_none());
    }

    #[test]
    fn split_removes_the_key_and_keeps_the_rest() {
        assert!(split_eagle_comments(r#"{"lastModified":5}"#, ItemId(1), 0).is_none());
        let (rest, comments) = split_eagle_comments(
            r#"{"lastModified":5,"comments":[{"id":"A","duration":1,"annotation":"a"},{"id":"A","duration":2}]}"#,
            ItemId(1),
            0,
        )
        .unwrap();
        assert_eq!(rest.as_deref(), Some(r#"{"lastModified":5}"#));
        assert_eq!(comments.len(), 1, "a duplicated id keeps the first");
        let (rest, comments) = split_eagle_comments(r#"{"comments":[]}"#, ItemId(1), 0).unwrap();
        assert_eq!(rest, None);
        assert!(comments.is_empty());
    }

    #[test]
    fn eagle_imports_merge_per_comment_around_suzaku_changes() {
        let db = db();
        let conn = db.conn();
        replace_from_eagle(conn, ItemId(1), &[region(1, "E1", "from eagle")]).unwrap();
        assert_eq!(
            edited(&db, 1) & EDIT_COMMENTS,
            0,
            "an import is not an edit"
        );
        replace_from_eagle(
            conn,
            ItemId(1),
            &[region(1, "E1", "eagle changed"), region(1, "E2", "two")],
        )
        .unwrap();
        let texts = |conn: &Connection| -> Vec<(String, String)> {
            list_comments(conn, ItemId(1))
                .unwrap()
                .into_iter()
                .map(|c| (c.id, c.text))
                .collect()
        };
        assert_eq!(
            texts(conn),
            [
                ("E1".into(), "eagle changed".into()),
                ("E2".into(), "two".into())
            ]
        );

        // Suzaku edits E1, deletes E2 and adds S1; Eagle meanwhile adds E3.
        upsert_comment(conn, &region(1, "E1", "suzaku's")).unwrap();
        delete_comment(conn, ItemId(1), "E2").unwrap();
        upsert_comment(conn, &region(1, "S1", "mine")).unwrap();
        let eagle_now = [
            region(1, "E1", "eagle again"),
            region(1, "E2", "two"),
            region(1, "E3", "added in eagle"),
        ];
        replace_from_eagle(conn, ItemId(1), &eagle_now).unwrap();
        assert_eq!(
            texts(conn),
            [
                ("E1".into(), "suzaku's".into()),
                ("S1".into(), "mine".into()),
                ("E3".into(), "added in eagle".into()),
            ],
            "Suzaku's pending changes win; Eagle's new comment is taken; the deleted one stays gone"
        );

        // Sync to Eagle: Eagle's array with Suzaku's changes applied keeps E3.
        let (changed, deleted) = pending_for_items(conn, &[ItemId(1)])
            .unwrap()
            .remove(&ItemId(1))
            .unwrap();
        assert_eq!(deleted, ["E2"]);
        let current = to_eagle_array(&eagle_now);
        let merged = merge_into_eagle(ItemId(1), &current, &changed, &deleted);
        let ids: Vec<&str> = merged
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["E1", "E3", "S1"]);
        assert_eq!(merged[0]["annotation"], "suzaku's");

        // Once synced, Eagle leads again for every comment.
        clear_synced(conn, &[1], i64::MAX).unwrap();
        assert!(pending_for_items(conn, &[ItemId(1)]).unwrap().is_empty());
        assert_eq!(edited(&db, 1) & EDIT_COMMENTS, 0);
        replace_from_eagle(conn, ItemId(1), &[region(1, "E1", "eagle later")]).unwrap();
        assert_eq!(texts(conn), [("E1".into(), "eagle later".into())]);
    }

    #[test]
    fn eagle_comments_without_ids_get_distinct_ones_and_keep_long_text() {
        let long = "x".repeat(phoenix_core::comment::MAX_COMMENT_CHARS + 5);
        let raw = json!({"comments": [{"annotation": long}, {"annotation": "b"}]}).to_string();
        let (_, comments) = split_eagle_comments(&raw, ItemId(1), 5).unwrap();
        assert_eq!(comments.len(), 2);
        assert_ne!(comments[0].id, comments[1].id);
        assert_eq!(
            comments[0].text.chars().count(),
            phoenix_core::comment::MAX_COMMENT_CHARS + 5,
            "Eagle's text is not cut"
        );
    }

    #[test]
    fn eagle_comments_without_usable_ids_keep_one_id_across_imports_and_syncs() {
        let db = db();
        let conn = db.conn();
        let eagle = json!([{"annotation": "no id"}, {"id": "bad id!", "annotation": "bad"}]);
        let import = |eagle: &Value| {
            let raw = json!({ "comments": eagle }).to_string();
            let (_, comments) = split_eagle_comments(&raw, ItemId(1), now_ms()).unwrap();
            replace_from_eagle(conn, ItemId(1), &comments).unwrap();
        };
        import(&eagle);
        let first: Vec<String> = list_comments(conn, ItemId(1))
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(
            first,
            eagle_comment_ids(ItemId(1), eagle.as_array().unwrap())
        );
        import(&eagle);
        assert_eq!(list_comments(conn, ItemId(1)).unwrap().len(), 2);

        // Edited in Suzaku, imported again: still one comment, Suzaku's text.
        let mut no_id = get_comment(conn, ItemId(1), &first[0]).unwrap().unwrap();
        no_id.text = "edited".into();
        upsert_comment(conn, &no_id).unwrap();
        import(&eagle);
        let texts: Vec<String> = list_comments(conn, ItemId(1))
            .unwrap()
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert_eq!(texts, ["edited", "bad"]);

        // Deleting the other one reaches Eagle, and the edit replaces its entry, with its id.
        delete_comment(conn, ItemId(1), &first[1]).unwrap();
        let (changed, deleted) = pending_for_items(conn, &[ItemId(1)])
            .unwrap()
            .remove(&ItemId(1))
            .unwrap();
        let merged = merge_into_eagle(ItemId(1), &eagle, &changed, &deleted);
        let merged = merged.as_array().unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["id"], json!(first[0]));
        assert_eq!(merged[0]["annotation"], "edited");

        // An untouched id-less entry is given its id when the array is written.
        let kept = merge_into_eagle(ItemId(1), &eagle, &[], &[]);
        assert_eq!(kept[0]["id"], json!(first[0]));
        assert_eq!(kept[1]["id"], json!(first[1]));
    }

    fn ids_of(conn: &Connection, item: u32) -> Vec<(String, String)> {
        list_comments(conn, ItemId(item))
            .unwrap()
            .into_iter()
            .map(|c| (c.id, c.text))
            .collect()
    }

    fn import(conn: &Connection, item: u32, eagle: &Value) {
        let raw = json!({ "comments": eagle }).to_string();
        let (_, comments) = split_eagle_comments(&raw, ItemId(item), 1).unwrap();
        replace_from_eagle(conn, ItemId(item), &comments).unwrap();
    }

    fn sync(conn: &Connection, item: u32, eagle: &Value) -> Value {
        let (changed, deleted) = pending_for_items(conn, &[ItemId(item)])
            .unwrap()
            .remove(&ItemId(item))
            .unwrap_or_default();
        merge_into_eagle(ItemId(item), eagle, &changed, &deleted)
    }

    #[test]
    fn id_less_ids_follow_content_not_position() {
        let item = ItemId(1);
        let a = json!({"annotation": "a", "lastModified": 1});
        let c = json!({"annotation": "c", "lastModified": 2});
        let alone = eagle_comment_ids(item, std::slice::from_ref(&a));
        let shifted = eagle_comment_ids(item, &[c.clone(), a.clone()]);
        assert_eq!(
            shifted[1], alone[0],
            "inserting before it does not re-key it"
        );
        assert_ne!(shifted[0], shifted[1]);
        // Identical comments get distinct ids.
        let twins = eagle_comment_ids(item, &[a.clone(), a.clone()]);
        assert_ne!(twins[0], twins[1]);
        assert_eq!(twins[0], alone[0]);
    }

    #[test]
    fn a_suzaku_delete_removes_the_right_id_less_comment_after_eagle_inserts_one() {
        let db = db();
        let conn = db.conn();
        let a = json!({"annotation": "a", "lastModified": 1});
        import(conn, 1, &json!([a]));
        let a_id = ids_of(conn, 1)[0].0.clone();
        delete_comment(conn, ItemId(1), &a_id).unwrap();

        // Eagle puts an id-less C in front of A.
        let c = json!({"annotation": "c", "lastModified": 2});
        let eagle = json!([c, a]);
        import(conn, 1, &eagle);
        assert_eq!(
            ids_of(conn, 1)
                .into_iter()
                .map(|(_, t)| t)
                .collect::<Vec<_>>(),
            ["c"]
        );
        let merged = sync(conn, 1, &eagle);
        let merged = merged.as_array().unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["annotation"], "c", "C stays, A goes");
    }

    #[test]
    fn an_edited_id_less_comment_is_not_duplicated_when_eagle_deletes_another() {
        let db = db();
        let conn = db.conn();
        let x = json!({"id": "X1", "annotation": "x"});
        let b = json!({"annotation": "b", "lastModified": 1});
        import(conn, 1, &json!([x, b]));
        let (b_id, _) = ids_of(conn, 1)[1].clone();
        let mut edited = get_comment(conn, ItemId(1), &b_id).unwrap().unwrap();
        edited.text = "b edited".into();
        upsert_comment(conn, &edited).unwrap();

        // Eagle deletes X, so B moves to the front.
        let eagle = json!([b]);
        import(conn, 1, &eagle);
        assert_eq!(ids_of(conn, 1), [(b_id.clone(), "b edited".to_string())]);
        let merged = sync(conn, 1, &eagle);
        assert_eq!(merged.as_array().unwrap().len(), 1);
        assert_eq!(merged[0]["id"], json!(b_id));
        assert_eq!(merged[0]["annotation"], "b edited");
    }

    #[test]
    fn a_generated_id_never_takes_an_id_already_in_the_array() {
        let db = db();
        let conn = db.conn();
        let c = json!({"annotation": "c"});
        let would_be = eagle_comment_ids(ItemId(1), std::slice::from_ref(&c))[0].clone();
        let a = json!({"id": would_be, "annotation": "a"});
        let eagle = json!([c, a]);
        let ids = eagle_comment_ids(ItemId(1), eagle.as_array().unwrap());
        assert_eq!(ids[1], would_be);
        assert_ne!(ids[0], would_be);
        import(conn, 1, &eagle);
        let texts: Vec<String> = ids_of(conn, 1).into_iter().map(|(_, t)| t).collect();
        assert_eq!(texts, ["c", "a"], "neither comment is dropped");
    }

    #[test]
    fn an_over_long_eagle_comment_can_be_moved_and_restored_but_not_rewritten() {
        let db = db();
        let conn = db.conn();
        let long = "x".repeat(phoenix_core::comment::MAX_COMMENT_CHARS + 1);
        let raw = json!({"comments": [{"id": "L1", "annotation": long}]}).to_string();
        let (_, comments) = split_eagle_comments(&raw, ItemId(1), 5).unwrap();
        replace_from_eagle(conn, ItemId(1), &comments).unwrap();

        // Moving it keeps the long text.
        let mut moved = comments[0].clone();
        moved.anchor = CommentAnchor::Time { seconds: 3.0 };
        upsert_comment(conn, &moved).unwrap();
        // Changing the text to another over-long one is refused.
        let mut rewritten = moved.clone();
        rewritten.text.push('y');
        assert!(upsert_comment(conn, &rewritten).is_err());
        // Deleted, then put back by an Undo.
        let removed = delete_comment(conn, ItemId(1), "L1").unwrap().unwrap();
        assert!(
            upsert_comment(conn, &removed).is_err(),
            "a new write is checked"
        );
        restore_comment(conn, &removed).unwrap();
        assert_eq!(list_comments(conn, ItemId(1)).unwrap(), vec![moved]);
    }

    #[test]
    fn writing_an_eagle_item_moves_its_comments_into_the_table() {
        let mut db = db();
        let mut eagle = item(3);
        eagle.eagle_extra_json = Some(
            r#"{"lastModified":7,"comments":[{"id":"E1","x":1,"y":2,"width":3,"height":4,"annotation":"eye"}]}"#
                .into(),
        );
        db.upsert_items_batch(&[eagle.clone()]).unwrap();
        let conn = db.conn();
        let stored: Option<String> = conn
            .query_row("SELECT eagle_extra_json FROM items WHERE id = 3", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stored.as_deref(), Some(r#"{"lastModified":7}"#));
        let listed = list_comments(conn, ItemId(3)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].text, "eye");
        assert_eq!(edited(&db, 3) & EDIT_COMMENTS, 0);
        assert_eq!(search_item_ids(conn, "eye").unwrap(), vec![3]);

        // A Suzaku edit survives Eagle re-sending the item.
        upsert_comment(conn, &region(3, "S1", "mine")).unwrap();
        db.upsert_items_batch(&[eagle]).unwrap();
        assert_eq!(list_comments(db.conn(), ItemId(3)).unwrap().len(), 2);
    }

    #[test]
    fn comments_for_items_groups_by_item() {
        let db = db();
        let conn = db.conn();
        upsert_comment(conn, &region(1, "A1", "a")).unwrap();
        upsert_comment(conn, &region(2, "B1", "b")).unwrap();
        upsert_comment(conn, &region(2, "B2", "c")).unwrap();
        let map = comments_for_items(conn, &[ItemId(2), ItemId(3)]).unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(map[&ItemId(2)].len(), 2);
        assert_eq!(all_comments(conn).unwrap().len(), 2);
    }
}
