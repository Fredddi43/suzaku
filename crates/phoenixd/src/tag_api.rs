//! Tag writes for the local tagger: a batch tag delta with provenance, and the routes that
//! create, regroup and delete tags.
//!
//! * `POST /api/item/tags` — one transaction per call for up to [`MAX_BATCH_ITEMS`] items.
//! * `POST /api/tag` — create tags with their group and optional parent.
//! * `GET /api/tag/list` — list all tags with group and `parentId`.
//! * `POST /api/tag/group` — set (or clear) the group of tags.
//! * `POST /api/tag/parent` — set (or clear) the parent of tags (cycle-checked).
//! * `POST /api/tag/delete` — delete tags that have no assignments (or, forced, any).
//!
//! Every route here is for the trusted local caller (the process holding the per-run
//! `rpc.token`) and answers `403` to a paired phone. Nothing here touches an Eagle library.

use std::collections::{HashMap, HashSet};

use axum::{Extension, Json, extract::State, response::Response};
use phoenix_core::{ItemId, TagId};
use phoenix_db::{PhoenixDb, tags::TagRepository};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{Value, json};

use crate::api::{
    ApiError, Caller, TagEntry, TagSource, lock_db, lock_db_writable, now_ms, parse_tag_entries,
    parse_tag_source, read_db, require_writable, resolve_item_id_vec, run_json, sql_err,
};
use crate::state::DaemonState;

/// Most items one `POST /api/item/tags` call may carry.
pub const MAX_BATCH_ITEMS: usize = 10_000;
// A shared delta is expanded once per id, including in the response.
const MAX_SHARED_CHANGES: usize = 250_000;
const MAX_SHARED_NAME_BYTES: usize = 16 * 1024 * 1024;

/// Colour of a tag group created on the fly.
const NEW_GROUP_COLOR: &str = "#8e8e93";

/// How the tagger should pace its writes so the desktop's catalog can settle between them
/// (advertised in `/api/library/info` as `tagWrite`). See `docs/design/tag-write-path.md`.
pub const RECOMMENDED_FLUSH_ITEMS: usize = 2_000;
pub const RECOMMENDED_MIN_GAP_MS: u64 = 45_000;

const FORBID_TAG_WRITE: &str = "Only the local daemon token may write tags this way";

/// Starts the write transaction the way the single-item route does: `BEGIN IMMEDIATE`, and a
/// busy library is a retryable `503`.
fn begin_write(db: &PhoenixDb) -> Result<Transaction<'_>, ApiError> {
    Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate).map_err(|error| {
        match error {
            rusqlite::Error::SqliteFailure(failure, _)
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                ApiError::new(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "The library is busy. Try again.",
                )
            }
            other => ApiError::internal(format!("begin tag write: {other}")),
        }
    })
}

// ---------------------------------------------------------------------------------------------
// POST /api/item/tags
// ---------------------------------------------------------------------------------------------

struct ItemDelta {
    id: String,
    add: Vec<TagEntry>,
    remove: Vec<String>,
    source: Option<TagSource>,
}

/// `POST /api/item/tags`: a tag delta for many items in one transaction.
///
/// Body: either `{ids: [...], addTags, removeTags, source, confidence}` (one delta for every
/// id) or `{items: [{id, addTags, removeTags, source?, confidence?}, ...], source?, confidence?}`
/// (the top-level `source`/`confidence` are the defaults). `addTags` entries are names or
/// `{name, confidence}`. `source` is required for anything added. `createTags: false` refuses
/// names the library does not have (default: they are created, ungrouped; create them with a
/// group first through `POST /api/tag`).
///
/// `suggested: true` adds reviewable suggestions. `removeSource` limits removals to assignments
/// still owned by that source with the same suggestion state. Both options apply to the entire
/// request. An existing assignment
/// is skipped on add. A missing item or unknown tag with creation disabled fails only that item.
pub async fn item_tags(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || item_tags_impl(&state, caller, &body)).await
}

fn id_string(value: &Value) -> Result<String, ApiError> {
    match value {
        Value::String(id) if !id.trim().is_empty() => Ok(id.clone()),
        Value::Number(number) if number.is_u64() => Ok(number.to_string()),
        _ => Err(ApiError::bad_request("item ids are strings or integers")),
    }
}

fn parse_item_deltas(body: &Value, caller: Caller) -> Result<Vec<ItemDelta>, ApiError> {
    let shared_source = parse_tag_source(body, caller)?;
    let count = body
        .get("ids")
        .or_else(|| body.get("items"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if !(1..=MAX_BATCH_ITEMS).contains(&count) {
        return Err(ApiError::bad_request(format!(
            "A call carries 1 to {MAX_BATCH_ITEMS} items"
        )));
    }
    let mut deltas = Vec::with_capacity(count);
    match (body.get("ids"), body.get("items")) {
        (Some(_), Some(_)) => {
            return Err(ApiError::bad_request("Send either ids or items, not both"));
        }
        (Some(Value::Array(ids)), None) => {
            let add = parse_tag_entries(body, "addTags", caller)?.unwrap_or_default();
            let remove = string_names(body, "removeTags")?;
            let bytes = add
                .iter()
                .map(|tag| tag.name.len())
                .chain(remove.iter().map(String::len))
                .sum::<usize>();
            if add.len() + remove.len() > MAX_SHARED_CHANGES / count
                || bytes > MAX_SHARED_NAME_BYTES / count
            {
                return Err(ApiError::bad_request(
                    "Shared tag delta too large. Send smaller batches.",
                ));
            }
            for id in ids {
                deltas.push(ItemDelta {
                    id: id_string(id)?,
                    add: add.clone(),
                    remove: remove.clone(),
                    source: shared_source.clone(),
                });
            }
        }
        (None, Some(Value::Array(items))) => {
            if body.get("addTags").is_some() || body.get("removeTags").is_some() {
                return Err(ApiError::bad_request(
                    "With items, put addTags/removeTags on each item",
                ));
            }
            for item in items {
                if item.get("removeSource").is_some() || item.get("suggested").is_some() {
                    return Err(ApiError::bad_request(
                        "Put removeSource and suggested on the batch",
                    ));
                }
                let id = id_string(item.get("id").unwrap_or(&Value::Null))?;
                let own_source = parse_tag_source(item, caller)?;
                deltas.push(ItemDelta {
                    id,
                    add: parse_tag_entries(item, "addTags", caller)?.unwrap_or_default(),
                    remove: string_names(item, "removeTags")?,
                    source: own_source.or_else(|| shared_source.clone()),
                });
            }
        }
        _ => return Err(ApiError::bad_request("Send ids or items as an array")),
    }
    if let Some(bad) = deltas
        .iter()
        .find(|delta| !delta.add.is_empty() && delta.source.is_none())
    {
        return Err(ApiError::bad_request(format!(
            "Item {}: addTags needs a source such as ai:wd3-v1",
            bad.id
        )));
    }
    Ok(deltas)
}

fn string_names(body: &Value, key: &str) -> Result<Vec<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(list)) => list
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| ApiError::bad_request(format!("{key} must hold strings")))
            })
            .collect(),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be an array"))),
    }
}

/// Resolves tag names to ids and creates the missing ones, remembering both.
struct TagBook<'a> {
    tx: &'a Transaction<'a>,
    create: bool,
    exact: HashMap<String, Option<u32>>,
    nocase: HashMap<String, Vec<u32>>,
    created: Vec<String>,
}

impl<'a> TagBook<'a> {
    fn new(tx: &'a Transaction<'a>, create: bool) -> Self {
        Self {
            tx,
            create,
            exact: HashMap::new(),
            nocase: HashMap::new(),
            created: Vec::new(),
        }
    }

    /// Read-only cached exact tag lookup (never creates a missing tag).
    fn exact_lookup(&mut self, name: &str) -> Result<Option<u32>, ApiError> {
        if let Some(&found) = self.exact.get(name) {
            return Ok(found);
        }
        let found: Option<u32> = self
            .tx
            .prepare_cached("SELECT id FROM tags WHERE name = ?1")
            .and_then(|mut stmt| stmt.query_row([name], |row| row.get(0)).optional())
            .map_err(sql_err("read tag id"))?;
        self.exact.insert(name.to_string(), found);
        Ok(found)
    }

    /// The tag to add under `name` (exact match, as the single-item route does).
    fn for_add(&mut self, name: &str) -> Result<Option<u32>, ApiError> {
        if let Some(found) = self.exact_lookup(name)? {
            return Ok(Some(found));
        }
        if !self.create {
            return Ok(None);
        }
        self.tx
            .prepare_cached("INSERT INTO tags (name, group_id) VALUES (?1, NULL)")
            .and_then(|mut stmt| stmt.execute([name]))
            .map_err(sql_err("insert tag"))?;
        let id = u32::try_from(self.tx.last_insert_rowid())
            .map_err(|_| ApiError::internal("tag id out of range"))?;
        self.created.push(name.to_string());
        self.exact.insert(name.to_string(), Some(id));
        self.nocase.clear();
        Ok(Some(id))
    }

    /// Every tag a removal of `name` means (names match without regard to case).
    fn for_remove(&mut self, name: &str) -> Result<Vec<u32>, ApiError> {
        if let Some(found) = self.nocase.get(name) {
            return Ok(found.clone());
        }
        let mut stmt = self
            .tx
            .prepare_cached("SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE")
            .map_err(sql_err("read tag id"))?;
        let ids: Vec<u32> = stmt
            .query_map([name], |row| row.get(0))
            .map_err(sql_err("read tag id"))?
            .collect::<Result<_, _>>()
            .map_err(sql_err("read tag id"))?;
        self.nocase.insert(name.to_string(), ids.clone());
        Ok(ids)
    }
}

fn request_key(key: &Value) -> Result<&str, ApiError> {
    key.as_str()
        .filter(|key| {
            (1..=96).contains(&key.len())
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
        .ok_or_else(|| ApiError::bad_request("Invalid tag request id"))
}

/// A retry after a lost HTTP response must return the very first additions. Recomputing
/// against the updated rows would return an empty delta and lose the ability to undo them.
fn receipt(
    conn: &rusqlite::Connection,
    key: &str,
    expected: Option<&blake3::Hash>,
) -> Result<Option<Value>, ApiError> {
    let row: Option<(Vec<u8>, String)> = conn
        .query_row(
            "SELECT payload_hash, result_json FROM tag_write_receipts WHERE request_id = ?1",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql_err("read tag receipt"))?;
    let Some((hash, json)) = row else {
        return Ok(None);
    };
    if expected.is_some_and(|value| hash != value.as_bytes()) {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "This tag request id already belongs to a different batch",
        ));
    }
    serde_json::from_str(&json)
        .map(Some)
        .map_err(|_| ApiError::internal("Invalid tag receipt"))
}

fn item_tags_impl(state: &DaemonState, caller: Caller, body: &Value) -> Result<Value, ApiError> {
    caller.require_trusted(FORBID_TAG_WRITE)?;
    if let Some(key) = body.get("receipt") {
        if !body.as_object().is_some_and(|o| o.len() == 1) {
            return Err(ApiError::bad_request("Send the receipt id alone"));
        }
        let db = read_db(state)?;
        return receipt(db.conn(), request_key(key)?, None)?
            .ok_or_else(|| ApiError::not_found("No stored receipt for that tag batch"));
    }
    let request = body
        .get("requestId")
        .map(request_key)
        .transpose()?
        .map(|key| (key, blake3::hash(body.to_string().as_bytes())));
    let deltas = parse_item_deltas(body, caller)?;
    let remove_source = match body.get("removeSource") {
        None => None,
        Some(value) => Some(
            parse_tag_source(&json!({"source":value}), caller)?
                .ok_or_else(|| ApiError::bad_request("removeSource must be a source string"))?
                .source,
        ),
    };
    let suggested = match body.get("suggested") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(ApiError::bad_request("suggested must be a boolean")),
    };
    let create = match body.get("createTags") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(ApiError::bad_request("createTags must be a boolean")),
    };

    let db = lock_db(state)?;
    let tx = begin_write(&db)?;
    if let Some((key, hash)) = &request
        && let Some(previous) = receipt(&tx, key, Some(hash))?
    {
        return Ok(previous);
    }
    // After the receipt: resending an edit that already went through still gets its reply.
    require_writable(state)?;
    let stamp = now_ms();
    let raw_ids: Vec<String> = deltas.iter().map(|delta| delta.id.clone()).collect();
    let resolved_ids = resolve_item_id_vec(&db, &raw_ids)?;
    let mut unique_ids = Vec::new();
    let mut seen_ids = HashSet::new();
    for id in resolved_ids.iter().flatten().copied() {
        if seen_ids.insert(id) {
            unique_ids.push(id);
        }
    }
    let mut current_by_item: HashMap<u32, HashMap<u32, (String, bool)>> =
        HashMap::with_capacity(unique_ids.len());
    if !unique_ids.is_empty() {
        let ids_json = serde_json::to_string(&unique_ids)
            .map_err(|e| ApiError::internal(format!("encode item ids: {e}")))?;
        let mut stmt = tx
            .prepare_cached(
                "SELECT item_id, tag_id, source, suggested FROM item_tags
                 WHERE item_id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(sql_err("read item tags"))?;
        let rows = stmt
            .query_map([ids_json], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })
            .map_err(sql_err("read item tags"))?;
        for row in rows {
            let (item_id, tag_id, source, is_suggested) = row.map_err(sql_err("read item tags"))?;
            current_by_item
                .entry(item_id)
                .or_default()
                .insert(tag_id, (source, is_suggested));
        }
    }

    let mut book = TagBook::new(&tx, create);
    let mut results = Vec::with_capacity(deltas.len());
    let mut edits = Vec::new();
    let (mut tags_added, mut tags_removed) = (0usize, 0usize);

    'items: for (delta, resolved) in deltas.iter().zip(&resolved_ids) {
        let Some(numeric) = *resolved else {
            results.push(json!({"id": delta.id, "error": "not found"}));
            continue;
        };
        // Resolve the entire item before editing it. A missing vocabulary entry must not
        // leave half an item changed, or a rollback ledger with no record of those changes.
        let mut additions = Vec::with_capacity(delta.add.len());
        let mut seen = HashSet::new();
        for entry in &delta.add {
            let name = entry.name.trim();
            if name.is_empty() || !seen.insert(name) {
                continue;
            }
            let Some(tag) = book.for_add(name)? else {
                results.push(json!({
                    "id": delta.id, "numericId": numeric, "added": [], "removed": [],
                    "skipped": [], "error": format!("unknown tag {name}"),
                }));
                continue 'items;
            };
            additions.push((name, tag, entry.confidence_bps));
        }
        let current = current_by_item.entry(numeric).or_default();

        let (mut removed, mut removed_ids) = (Vec::new(), Vec::new());
        let mut skipped = Vec::new();
        for name in &delta.remove {
            let name = name.trim();
            // Guarded removals use the exact ledger spelling. An unrelated case variant
            // (even one assigned by the same model) must survive a rollback.
            let matches: Vec<u32> = if remove_source.is_some() {
                book.exact_lookup(name)?.into_iter().collect()
            } else {
                book.for_remove(name)?
            };
            for tag in matches {
                if let (Some(required), Some((owner, pending))) =
                    (&remove_source, current.get(&tag))
                    && (required != owner || suggested != *pending)
                {
                    skipped.push(name.to_string());
                    continue;
                }
                if current.remove(&tag).is_some() {
                    tx.prepare_cached("DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2")
                        .and_then(|mut stmt| stmt.execute(rusqlite::params![numeric, tag]))
                        .map_err(sql_err("remove item tag"))?;
                    removed.push(name.to_string());
                    removed_ids.push(TagId(tag));
                }
            }
        }

        let (mut added, mut added_ids) = (Vec::new(), Vec::new());
        for (name, tag, confidence_bps) in additions {
            if current.contains_key(&tag) {
                skipped.push(name.to_string());
                continue;
            }
            let source = delta
                .source
                .as_ref()
                .map_or("", |source| source.source.as_str());
            let confidence = confidence_bps.or_else(|| {
                delta
                    .source
                    .as_ref()
                    .and_then(|source| source.confidence_bps)
            });
            tx.prepare_cached(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
                 VALUES (?1, ?2, ?6, ?3, ?4, ?5)",
            )
            .and_then(|mut stmt| {
                stmt.execute(rusqlite::params![numeric, tag, source, stamp, confidence, suggested])
            })
            .map_err(sql_err("insert item tag"))?;
            current.insert(tag, (source.to_string(), suggested));
            added.push(name.to_string());
            added_ids.push(TagId(tag));
        }
        results.push(json!({
            "id": delta.id, "numericId": numeric, "added": added, "removed": removed,
            "skipped": skipped,
        }));
        if added_ids.is_empty() && removed_ids.is_empty() {
            continue;
        }
        tags_added += added_ids.len();
        tags_removed += removed_ids.len();
        edits.push((ItemId(numeric), added_ids, removed_ids));
    }
    let created = book.created.clone();
    drop(book);
    let ids: Vec<_> = edits.iter().map(|(id, _, _)| *id).collect();
    let modified =
        phoenix_db::tags::finish_item_edits(&tx, &ids, &ids).map_err(crate::api::storage)?;
    let result = json!({
        "requested": deltas.len(),
        "updated": edits.len(),
        "tagsAdded": tags_added,
        "tagsRemoved": tags_removed,
        "createdTags": created,
        "results": results,
    });
    if let Some((key, hash)) = request {
        tx.execute(
            "INSERT INTO tag_write_receipts(request_id, payload_hash, result_json) VALUES (?1, ?2, ?3)",
            rusqlite::params![key, hash.as_bytes(), result.to_string()],
        ).map_err(sql_err("store tag receipt"))?;
        tx.execute(
            "DELETE FROM tag_write_receipts WHERE seq <= (SELECT max(seq) - 8 FROM tag_write_receipts)",
            [],
        ).map_err(sql_err("expire tag receipts"))?;
    }
    tx.commit().map_err(sql_err("commit tag batch"))?;

    if !edits.is_empty() {
        state.index_tags_edited(&db, &edits, suggested, &modified, &[]);
        state.similarity_cache.metadata_write(edits.len() as u64);
    } else if !created.is_empty() {
        state.bump_epoch();
    }
    drop(db);
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// Tag management
// ---------------------------------------------------------------------------------------------

struct GroupCache {
    by_key: std::collections::HashMap<String, i64>,
    names: std::collections::HashMap<i64, String>,
}

impl GroupCache {
    fn load(tx: &Transaction<'_>) -> Result<Self, ApiError> {
        let mut by_key = std::collections::HashMap::new();
        let mut names = std::collections::HashMap::new();
        let mut stmt = tx
            .prepare("SELECT id, name FROM tag_groups ORDER BY id")
            .map_err(sql_err("read tag groups"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sql_err("read tag groups"))?;
        for row in rows {
            let (id, name) = row.map_err(sql_err("read tag groups"))?;
            by_key.entry(name.to_ascii_lowercase()).or_insert(id);
            names.insert(id, name);
        }
        Ok(Self { by_key, names })
    }

    fn resolve(
        &mut self,
        tx: &Transaction<'_>,
        key: &Value,
        create: bool,
        created_groups: &mut Vec<String>,
    ) -> Result<i64, ApiError> {
        let text = match key {
            Value::String(text) => text.trim().to_string(),
            Value::Number(number) => number.to_string(),
            _ => return Err(ApiError::bad_request("group is a name or an id")),
        };
        if text.is_empty() {
            return Err(ApiError::bad_request("group is a name or an id"));
        }
        let lookup = text.to_ascii_lowercase();
        if let Some(&id) = self.by_key.get(&lookup) {
            return Ok(id);
        }
        if let Ok(numeric) = text.parse::<i64>()
            && self.names.contains_key(&numeric)
        {
            return Ok(numeric);
        }
        if !create {
            return Err(ApiError::not_found(format!(
                "tag group {text} not found (createGroup: true makes it)"
            )));
        }
        tx.prepare_cached(
            "INSERT INTO tag_groups (name, color_hex, collapsed_by_default) VALUES (?1, ?2, 0)",
        )
        .and_then(|mut stmt| stmt.execute(rusqlite::params![text, NEW_GROUP_COLOR]))
        .map_err(sql_err("create tag group"))?;
        let id = tx.last_insert_rowid();
        self.by_key.insert(lookup, id);
        self.names.insert(id, text.clone());
        created_groups.push(text);
        Ok(id)
    }

    fn name(&self, id: Option<i64>) -> Value {
        match id.and_then(|id| self.names.get(&id)) {
            Some(name) => json!(name),
            None => Value::Null,
        }
    }
}

/// One `{name, group?, parentId?, createGroup?}` request entry; a bare string is a name.
struct TagRequest {
    name: String,
    group: Option<Value>,
    parent: Option<Value>,
    create_group: bool,
}

fn parse_tag_requests(body: &Value, regroup: bool) -> Result<Vec<TagRequest>, ApiError> {
    let top_create = matches!(body.get("createGroup"), Some(Value::Bool(true)));
    let top_parent = body.get("parentId").or_else(|| body.get("parent"));
    let single;
    let list: &[Value] = match body.get("tags") {
        Some(Value::Array(list)) => list,
        Some(Value::Null) | None => {
            single = [body.clone()];
            &single
        }
        Some(_) => return Err(ApiError::bad_request("tags must be an array")),
    };
    let mut requests = Vec::with_capacity(list.len());
    for entry in list {
        let (name, group, parent, create) = match entry {
            Value::String(name) => (name.as_str(), body.get("group"), top_parent, top_create),
            Value::Object(map) => (
                map.get("name").and_then(Value::as_str).unwrap_or(""),
                map.get("group").or_else(|| body.get("group")),
                map.get("parentId")
                    .or_else(|| map.get("parent"))
                    .or(top_parent),
                matches!(map.get("createGroup"), Some(Value::Bool(true))) || top_create,
            ),
            _ => return Err(ApiError::bad_request("tags hold names or {name, group}")),
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(ApiError::bad_request("a tag needs a name"));
        }
        if regroup && group.is_none() {
            return Err(ApiError::bad_request("Specify group, or null to clear it"));
        }
        requests.push(TagRequest {
            name: name.to_string(),
            group: group.filter(|value| !value.is_null()).cloned(),
            parent: parent.filter(|value| !value.is_null()).cloned(),
            create_group: create,
        });
    }
    if requests.is_empty() || requests.len() > MAX_BATCH_ITEMS {
        return Err(ApiError::bad_request(format!(
            "A call carries 1 to {MAX_BATCH_ITEMS} tags"
        )));
    }
    Ok(requests)
}

type TagMeta = (u32, Option<i64>, Option<u32>);
type ResolvedTag = (u32, String, Option<i64>, Option<u32>);

/// The tag called `name`: the exact name, else the one tag that matches without regard to case.
fn find_tag(tx: &Transaction<'_>, name: &str) -> Result<Option<TagMeta>, ApiError> {
    let exact = tx
        .prepare_cached("SELECT id, group_id, parent_id FROM tags WHERE name = ?1")
        .and_then(|mut stmt| {
            stmt.query_row([name], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<u32>>(2)?,
                ))
            })
            .optional()
        })
        .map_err(sql_err("read tag"))?;
    if exact.is_some() {
        return Ok(exact);
    }
    let mut stmt = tx
        .prepare_cached(
            "SELECT id, group_id, parent_id FROM tags WHERE name = ?1 COLLATE NOCASE LIMIT 2",
        )
        .map_err(sql_err("read tag"))?;
    let found: Vec<TagMeta> = stmt
        .query_map([name], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(sql_err("read tag"))?
        .collect::<Result<_, _>>()
        .map_err(sql_err("read tag"))?;
    Ok(match found.as_slice() {
        [one] => Some(*one),
        _ => None,
    })
}

/// Resolves a tag reference (`id` integer or tag name/numeric string) to `(id, name, group_id, parent_id)`.
fn resolve_tag_ref(
    tx: &Transaction<'_>,
    value: &Value,
    label: &str,
) -> Result<ResolvedTag, ApiError> {
    let by_id = |id: u32| -> Result<Option<ResolvedTag>, ApiError> {
        tx.prepare_cached("SELECT id, name, group_id, parent_id FROM tags WHERE id = ?1")
            .and_then(|mut stmt| {
                stmt.query_row([id], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<u32>>(3)?,
                    ))
                })
                .optional()
            })
            .map_err(sql_err("read tag"))
    };
    match value {
        Value::Number(num) => {
            let id = num
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| ApiError::bad_request(format!("invalid {label}")))?;
            by_id(id)?.ok_or_else(|| ApiError::not_found(format!("tag {id} not found")))
        }
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request(format!("{label} must be non-empty")));
            }
            if let Some((id, group_id, parent_id)) = find_tag(tx, trimmed)? {
                let name: String = tx
                    .prepare_cached("SELECT name FROM tags WHERE id = ?1")
                    .and_then(|mut stmt| stmt.query_row([id], |r| r.get(0)))
                    .map_err(sql_err("read tag name"))?;
                return Ok((id, name, group_id, parent_id));
            }
            if let Ok(id) = trimmed.parse::<u32>()
                && let Some(hit) = by_id(id)?
            {
                return Ok(hit);
            }
            Err(ApiError::not_found(format!("tag {trimmed} not found")))
        }
        _ => Err(ApiError::bad_request(format!(
            "{label} must be a tag id or name"
        ))),
    }
}

fn format_tag_ref_display(value: &Value) -> String {
    match value {
        Value::Number(num) => num
            .as_u64()
            .map(|v| v.to_string())
            .unwrap_or_else(|| value.to_string()),
        Value::String(raw) => raw.trim().to_string(),
        _ => value.to_string(),
    }
}

fn resolve_visible_tag_ref(
    tx: &Transaction<'_>,
    value: &Value,
    label: &str,
    hidden_ids: &HashSet<TagId>,
) -> Result<ResolvedTag, ApiError> {
    let resolved = resolve_tag_ref(tx, value, label)?;
    if hidden_ids.contains(&TagId(resolved.0)) {
        return Err(ApiError::not_found(format!(
            "tag {} not found",
            format_tag_ref_display(value)
        )));
    }
    Ok(resolved)
}

fn preload_exact_tags<'a>(
    tx: &Transaction<'_>,
    names: impl Iterator<Item = &'a str>,
) -> Result<HashMap<String, TagMeta>, ApiError> {
    let list: Vec<&str> = names.collect();
    let mut map = HashMap::with_capacity(list.len());
    if list.is_empty() {
        return Ok(map);
    }
    let names_json = serde_json::to_string(&list)
        .map_err(|e| ApiError::internal(format!("encode tag names: {e}")))?;
    let mut stmt = tx
        .prepare_cached(
            "SELECT name, id, group_id, parent_id FROM tags WHERE name IN (SELECT value FROM json_each(?1))",
        )
        .map_err(sql_err("read tags"))?;
    let rows = stmt
        .query_map([names_json], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<u32>>(3)?,
            ))
        })
        .map_err(sql_err("read tags"))?;
    for row in rows {
        let (name, id, group_id, parent_id) = row.map_err(sql_err("read tags"))?;
        map.insert(name, (id, group_id, parent_id));
    }
    Ok(map)
}

/// `GET /api/tag/list`: returns every visible tag with its `id`, `name`, `group`, `groupId`, and
/// `parentId`, excluding vault-only tags whose only items are in folders locked for the session.
pub async fn tag_list(State(state): State<DaemonState>) -> Response {
    run_json(move || {
        let db = read_db(&state)?;
        let caller = crate::api::current_caller();
        let session_id = if caller.is_browser_extension {
            None
        } else {
            crate::api::current_session_id()
        };
        let locked_ids = state
            .locked_folder_ids_for(&db, session_id)
            .map_err(crate::api::storage)?;
        let groups: HashMap<i64, String> = db
            .list_tag_groups()
            .map_err(crate::api::storage)?
            .into_iter()
            .map(|g| (i64::from(g.id.0), g.name))
            .collect();
        let tags = crate::api::visible_tags(&db, &locked_ids)?;
        let out: Vec<Value> = tags
            .into_iter()
            .map(|tag| {
                let group_id = tag.group_id.map(|g| i64::from(g.0));
                let group_name = group_id
                    .and_then(|id| groups.get(&id))
                    .map(|n| json!(n))
                    .unwrap_or(Value::Null);
                json!({
                    "id": tag.id.0,
                    "name": tag.name,
                    "group": group_name,
                    "groupId": group_id,
                    "parentId": tag.parent_id.map(|p| p.0),
                })
            })
            .collect();
        Ok(json!({ "tags": out }))
    })
    .await
}

/// Core implementation of tag creation shared by `POST /api/tag` and MCP `suzaku_create_tag`.
pub(crate) fn create_tags_impl(
    state: &DaemonState,
    body: &Value,
    session_id: Option<u64>,
    hide_locked_parents: bool,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let requests = parse_tag_requests(body, false)?;
    let db = lock_db_writable(state)?;
    let locked_ids = if hide_locked_parents {
        state
            .locked_folder_ids_for(&db, session_id)
            .map_err(crate::api::storage)?
    } else {
        Vec::new()
    };
    let tx = begin_write(&db)?;
    let hidden_ids = if hide_locked_parents {
        crate::api::hidden_tag_ids_in_conn(&tx, &locked_ids)?
    } else {
        HashSet::new()
    };
    let mut groups = GroupCache::load(&tx)?;
    let mut existing = preload_exact_tags(&tx, requests.iter().map(|r| r.name.as_str()))?;
    let mut created_groups = Vec::new();
    let mut any_created = false;
    let mut created_links: Vec<(TagId, Option<TagId>)> = Vec::new();
    let mut out = Vec::with_capacity(requests.len());
    for request in &requests {
        let existing_hit = match existing.get(&request.name).copied() {
            Some(hit) => Some(hit),
            None if hide_locked_parents => find_tag(&tx, &request.name)?,
            None => None,
        };
        let (id, created, group, parent_id) = match existing_hit {
            Some((id, existing_group, existing_parent)) => {
                if hide_locked_parents && hidden_ids.contains(&TagId(id)) {
                    return Err(ApiError::new(
                        axum::http::StatusCode::CONFLICT,
                        "tag name is unavailable",
                    ));
                }
                let visible_parent =
                    existing_parent.filter(|pid| !hidden_ids.contains(&TagId(*pid)));
                (id, false, existing_group, visible_parent)
            }
            None => {
                let group = request
                    .group
                    .as_ref()
                    .map(|key| groups.resolve(&tx, key, request.create_group, &mut created_groups))
                    .transpose()?;
                let parent_id = request
                    .parent
                    .as_ref()
                    .map(|key| Ok(resolve_visible_tag_ref(&tx, key, "parentId", &hidden_ids)?.0))
                    .transpose()?;
                tx.prepare_cached(
                    "INSERT INTO tags (name, group_id, parent_id) VALUES (?1, ?2, ?3)",
                )
                .and_then(|mut stmt| {
                    stmt.execute(rusqlite::params![request.name, group, parent_id])
                })
                .map_err(sql_err("insert tag"))?;
                any_created = true;
                let id = u32::try_from(tx.last_insert_rowid())
                    .map_err(|_| ApiError::internal("tag id out of range"))?;
                if let Some(pid) = parent_id {
                    created_links.push((TagId(id), Some(TagId(pid))));
                }
                existing.insert(request.name.clone(), (id, group, parent_id));
                (id, true, group, parent_id)
            }
        };
        out.push(json!({
            "id": id, "name": request.name, "created": created,
            "group": groups.name(group), "groupId": group,
            "parentId": parent_id,
        }));
    }
    tx.commit().map_err(sql_err("commit tag create"))?;
    if !created_links.is_empty() {
        state.index_tag_links_created(&db, &created_links);
    } else if any_created || !created_groups.is_empty() {
        state.bump_epoch();
    }
    drop(db);
    Ok(json!({"tags": out, "createdGroups": created_groups}))
}

/// `POST /api/tag`: creates tags, each with its group and optional `parentId`. Body
/// `{name, group?, parentId?, createGroup?}` or
/// `{tags: [{name, group?, parentId?, createGroup?}], createGroup?}`. A tag that exists is left as
/// it is (its group and parent too: change them with `POST /api/tag/group` / `POST /api/tag/parent`)
/// and reported with `created: false`. An unknown group is `404` unless `createGroup` is true.
pub async fn tag_create(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        caller.require_trusted(FORBID_TAG_WRITE)?;
        create_tags_impl(&state, &body, crate::api::current_session_id(), false)
    })
    .await
}

/// `POST /api/tag/group`: sets the group of tags (`group: null` clears it). Body `{name, group,
/// createGroup?}` or `{tags: [{name, group, createGroup?}]}`. An unknown tag is `404` and
/// nothing changes.
pub async fn tag_set_group(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        caller.require_trusted(FORBID_TAG_WRITE)?;
        require_writable(&state)?;
        let requests = parse_tag_requests(&body, true)?;
        let db = lock_db_writable(&state)?;
        let tx = begin_write(&db)?;
        let mut groups = GroupCache::load(&tx)?;
        let existing = preload_exact_tags(&tx, requests.iter().map(|r| r.name.as_str()))?;
        let mut created_groups = Vec::new();
        let mut out = Vec::with_capacity(requests.len());
        for request in &requests {
            let (id, _, parent_id) = match existing.get(&request.name).copied() {
                Some(hit) => hit,
                None => find_tag(&tx, &request.name)?.ok_or_else(|| {
                    ApiError::not_found(format!("tag {} not found", request.name))
                })?,
            };
            let group = request
                .group
                .as_ref()
                .map(|key| groups.resolve(&tx, key, request.create_group, &mut created_groups))
                .transpose()?;
            tx.prepare_cached("UPDATE tags SET group_id = ?1 WHERE id = ?2")
                .and_then(|mut stmt| stmt.execute(rusqlite::params![group, id]))
                .map_err(sql_err("set tag group"))?;
            out.push(json!({
                "id": id, "name": request.name,
                "group": groups.name(group), "groupId": group,
                "parentId": parent_id,
            }));
        }
        tx.commit().map_err(sql_err("commit tag group"))?;
        state.bump_epoch();
        drop(db);
        Ok(json!({"tags": out, "createdGroups": created_groups}))
    })
    .await
}

/// Core implementation of tag reparenting shared by `POST /api/tag/parent` (trusted desktop
/// and authenticated paired mobile callers) and MCP `suzaku_set_tag_parent`.
pub(crate) fn set_tag_parent_impl(
    state: &DaemonState,
    body: &Value,
    session_id: Option<u64>,
    hide_locked_tags: bool,
) -> Result<Value, ApiError> {
    require_writable(state)?;
    let single;
    let entries: &[Value] = match body.get("tags") {
        Some(Value::Array(list)) => list,
        Some(Value::Null) | None => {
            single = [body.clone()];
            &single
        }
        Some(_) => return Err(ApiError::bad_request("tags must be an array")),
    };
    if entries.is_empty() || entries.len() > MAX_BATCH_ITEMS {
        return Err(ApiError::bad_request(format!(
            "A call carries 1 to {MAX_BATCH_ITEMS} tags"
        )));
    }
    let db = lock_db_writable(state)?;
    let locked_ids = if hide_locked_tags {
        state
            .locked_folder_ids_for(&db, session_id)
            .map_err(crate::api::storage)?
    } else {
        Vec::new()
    };
    let tx = begin_write(&db)?;
    let hidden_ids = if hide_locked_tags {
        crate::api::hidden_tag_ids_in_conn(&tx, &locked_ids)?
    } else {
        HashSet::new()
    };
    let groups = GroupCache::load(&tx)?;
    let mut out = Vec::with_capacity(entries.len());
    let mut reparented: Vec<(TagId, Option<TagId>)> = Vec::with_capacity(entries.len());
    for entry in entries {
        let Value::Object(map) = entry else {
            return Err(ApiError::bad_request(
                "tags entries must be objects with id or name and parentId",
            ));
        };
        let target_val = map
            .get("id")
            .or_else(|| map.get("name"))
            .ok_or_else(|| ApiError::bad_request("Specify id or name"))?;
        let (id, name, group_id, _) = resolve_visible_tag_ref(&tx, target_val, "tag", &hidden_ids)?;
        let raw_parent = map
            .get("parentId")
            .or_else(|| map.get("parent"))
            .or_else(|| body.get("parentId"))
            .or_else(|| body.get("parent"))
            .ok_or_else(|| ApiError::bad_request("Specify parentId, or null to move to root"))?;
        let new_parent = if raw_parent.is_null() {
            None
        } else {
            Some(resolve_visible_tag_ref(&tx, raw_parent, "parentId", &hidden_ids)?.0)
        };
        phoenix_db::manage::reparent_tag(&tx, TagId(id), new_parent.map(TagId)).map_err(|err| {
            match err {
                phoenix_core::PhoenixError::InvalidInput(msg) => ApiError::bad_request(msg),
                phoenix_core::PhoenixError::NotFound(msg) => ApiError::not_found(msg),
                other => crate::api::storage(other),
            }
        })?;
        reparented.push((TagId(id), new_parent.map(TagId)));
        out.push(json!({
            "id": id,
            "name": name,
            "group": groups.name(group_id),
            "groupId": group_id,
            "parentId": new_parent,
        }));
    }
    tx.commit().map_err(sql_err("commit tag reparent"))?;
    state.index_tags_reparented(&db, &reparented);
    drop(db);
    Ok(json!({ "tags": out }))
}

/// `POST /api/tag/parent`: reparents one or more tags (`parentId: null` moves to root).
/// Body `{id | name, parentId}` or `{tags: [{id | name, parentId}]}`. Rejects self-parenting and
/// cycles with `400 Bad Request` and missing tags/parents with `404 Not Found`.
/// Allowed for both trusted local callers and authenticated paired mobile callers when Read-Only
/// Mode is off.
pub async fn tag_set_parent(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        set_tag_parent_impl(
            &state,
            &body,
            crate::api::current_session_id(),
            !caller.trusted,
        )
    })
    .await
}

/// `POST /api/tag/delete`: deletes tags. Body `{name | names: [...] | tags: [...], force?}`.
/// A tag with any assignment (confirmed or suggested) is refused with `409` and nothing is
/// deleted, unless `force` is true: then it is first taken off its items. A name that does not
/// exist is already gone and is reported under `missing`. Folder `tags` lists hold names and are
/// not touched.
pub async fn tag_delete(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        caller.require_trusted(FORBID_TAG_WRITE)?;
        require_writable(&state)?;
        let force = matches!(body.get("force"), Some(Value::Bool(true)));
        let names = delete_names(&body)?;
        let db = lock_db_writable(&state)?;
        let tx = begin_write(&db)?;
        let existing = preload_exact_tags(&tx, names.iter().map(String::as_str))?;
        let mut resolved = Vec::with_capacity(names.len());
        let mut missing = Vec::new();
        for name in &names {
            let hit = match existing.get(name).copied() {
                Some(hit) => Some(hit),
                None => find_tag(&tx, name)?,
            };
            match hit {
                Some((id, _, _)) => resolved.push((id, name.clone())),
                None => missing.push(name.clone()),
            }
        }
        let mut unique_ids: Vec<u32> = resolved.iter().map(|(id, _)| *id).collect();
        unique_ids.sort_unstable();
        unique_ids.dedup();
        let mut counts: HashMap<u32, i64> = HashMap::with_capacity(unique_ids.len());
        if !unique_ids.is_empty() {
            let ids_json = serde_json::to_string(&unique_ids)
                .map_err(|e| ApiError::internal(format!("encode tag ids: {e}")))?;
            let mut stmt = tx
                .prepare_cached(
                    "SELECT tag_id, COUNT(*) FROM item_tags
                     WHERE tag_id IN (SELECT value FROM json_each(?1))
                     GROUP BY tag_id",
                )
                .map_err(sql_err("count tag assignments"))?;
            let rows = stmt
                .query_map([ids_json], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(sql_err("count tag assignments"))?;
            for row in rows {
                let (id, count) = row.map_err(sql_err("count tag assignments"))?;
                counts.insert(id, count);
            }
        }
        let mut found = Vec::with_capacity(resolved.len());
        let mut refused = Vec::new();
        for (id, name) in resolved {
            let assigned = counts.get(&id).copied().unwrap_or(0);
            if assigned > 0 && !force {
                refused.push(format!("{name} ({assigned} items)"));
            }
            found.push((id, name, assigned));
        }
        if !refused.is_empty() {
            return Err(ApiError::new(
                axum::http::StatusCode::CONFLICT,
                format!(
                    "Not deleted: {} still on items (nothing was deleted; force: true takes them off first)",
                    refused.join(", ")
                ),
            ));
        }
        let mut changed = Vec::new();
        let assigned_ids: Vec<u32> = unique_ids
            .iter()
            .copied()
            .filter(|id| counts.get(id).copied().unwrap_or(0) > 0)
            .collect();
        if !assigned_ids.is_empty() {
            let assigned_json = serde_json::to_string(&assigned_ids)
                .map_err(|e| ApiError::internal(format!("encode assigned tag ids: {e}")))?;
            let mut stmt = tx
                .prepare_cached(
                    "SELECT DISTINCT item_id FROM item_tags
                     WHERE tag_id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(sql_err("read tag items"))?;
            let items: Vec<u32> = stmt
                .query_map([&assigned_json], |row| row.get(0))
                .map_err(sql_err("read tag items"))?
                .collect::<Result<_, _>>()
                .map_err(sql_err("read tag items"))?;
            drop(stmt);
            tx.prepare_cached(
                "DELETE FROM item_tags WHERE tag_id IN (SELECT value FROM json_each(?1))",
            )
            .and_then(|mut stmt| stmt.execute([&assigned_json]))
            .map_err(sql_err("remove tag assignments"))?;
            changed.extend(items.into_iter().map(ItemId));
        }
        if !unique_ids.is_empty() {
            // Promote direct children of each deleted tag to the nearest surviving ancestor so
            // deleting a parent (or a chain of parents) never orphans any surviving subtree.
            let deleting: std::collections::HashSet<u32> = unique_ids.iter().copied().collect();
            for &id in &unique_ids {
                let mut cursor: Option<u32> = tx
                    .prepare_cached("SELECT parent_id FROM tags WHERE id = ?1")
                    .and_then(|mut s| s.query_row([id], |r| r.get(0)))
                    .unwrap_or(None);
                let mut seen = std::collections::HashSet::from([id]);
                while let Some(p) = cursor {
                    if !deleting.contains(&p) {
                        break;
                    }
                    if !seen.insert(p) {
                        cursor = None;
                        break;
                    }
                    cursor = tx
                        .prepare_cached("SELECT parent_id FROM tags WHERE id = ?1")
                        .and_then(|mut s| s.query_row([p], |r| r.get(0)))
                        .unwrap_or(None);
                }
                tx.prepare_cached("UPDATE tags SET parent_id = ?1 WHERE parent_id = ?2")
                    .and_then(|mut s| s.execute(rusqlite::params![cursor, id]))
                    .map_err(sql_err("promote child tags"))?;
            }
            let all_json = serde_json::to_string(&unique_ids)
                .map_err(|e| ApiError::internal(format!("encode deleted tag ids: {e}")))?;
            tx.prepare_cached("DELETE FROM tags WHERE id IN (SELECT value FROM json_each(?1))")
                .and_then(|mut stmt| stmt.execute([all_json]))
                .map_err(sql_err("delete tag"))?;
        }
        let dropped: Vec<TagId> = unique_ids.into_iter().map(TagId).collect();
        let modified = phoenix_db::tags::finish_item_edits(&tx, &changed, &changed)
            .map_err(crate::api::storage)?;
        tx.commit().map_err(sql_err("commit tag delete"))?;
        if !dropped.is_empty() {
            state.index_tags_edited(&db, &[], false, &modified, &dropped);
            state.similarity_cache.metadata_write(modified.len() as u64);
        }
        drop(db);
        Ok(json!({
            "deleted": found.iter().map(|(_, name, assigned)| json!({"name": name, "items": assigned})).collect::<Vec<_>>(),
            "missing": missing,
        }))
    })
    .await
}

fn delete_names(body: &Value) -> Result<Vec<String>, ApiError> {
    let mut names = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push = |value: &Value| -> Result<(), ApiError> {
        let name = match value {
            Value::String(name) => name.as_str(),
            Value::Object(map) => map.get("name").and_then(Value::as_str).unwrap_or(""),
            _ => "",
        }
        .trim();
        if name.is_empty() {
            return Err(ApiError::bad_request("tags are named by non-empty strings"));
        }
        if seen.insert(name.to_string()) {
            names.push(name.to_string());
        }
        Ok(())
    };
    if let Some(name) = body.get("name") {
        push(name)?;
    }
    for key in ["names", "tags"] {
        match body.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Array(list)) => {
                for value in list {
                    push(value)?;
                }
            }
            Some(_) => return Err(ApiError::bad_request(format!("{key} must be an array"))),
        }
    }
    if names.is_empty() || names.len() > MAX_BATCH_ITEMS {
        return Err(ApiError::bad_request(format!(
            "A call names 1 to {MAX_BATCH_ITEMS} tags"
        )));
    }
    Ok(names)
}
