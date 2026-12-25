//! Smart Auto-Filing Rules HTTP API and capture/import integration.
//!
//! * `GET /api/rules/list` — lists persisted auto-filing rules from `<data_dir>/auto_filing_rules.json`.
//! * `POST /api/rules/save` — creates or updates a rule (respects Read-Only Mode `423`, validates
//!   bounds, verifies target folders exist and are not password-locked).
//! * `POST /api/rules/delete` — deletes a rule by `id` (respects Read-Only Mode `423`).
//! * `POST /api/rules/preview` — dry-runs a rule (inline or by id) or all enabled rules against
//!   existing unprotected items, returning match counts and sample proposed changes.
//! * `POST /api/rules/apply` — applies matched changes transactionally via a [`ChangeSet`]
//!   with full `op_log` / undo support, skipping password-locked folders and items, and respecting
//!   Read-Only Mode `423`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::{Extension, Json, extract::State, http::StatusCode, response::Response};
use phoenix_core::auto_filing::{
    AUTO_FILING_ACTOR, AutoFilingRule, FilingPlan, ItemInput, MAX_RULES, RuleAction,
    evaluate_rules, load_rules, save_rules, scan_requirements, validate_rule, validate_ruleset,
};
use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, FolderId, ItemId, MediaKind, PhoenixError,
    Provenance, TagId, eagle_style_id,
};
use phoenix_db::PhoenixDb;
use phoenix_protocol::RpcResponse;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};

use crate::api::{
    ApiError, Caller, FORBID_LOCKED_FOLDER, lock_db_writable, now_ms, read_db, require_writable,
    resolve_folder_id, run_json, snapshot, sql_err, storage,
};
use crate::assistant::{MOBILE_ASSISTANT_ACTOR, new_change_set_id};
use crate::state::DaemonState;

/// Maximum request body size for `/api/rules/*` write/preview endpoints (256 KiB).
pub(crate) const MAX_RULES_BODY_BYTES: usize = 256 * 1024;
/// Default number of sample items returned by `POST /api/rules/preview`.
const DEFAULT_PREVIEW_LIMIT: usize = 50;
/// Hard ceiling on sample items returned by `POST /api/rules/preview`.
const MAX_PREVIEW_LIMIT: usize = 200;

static RULE_ID_SEQ: AtomicU64 = AtomicU64::new(0);

fn generate_rule_id() -> String {
    let ts = u64::try_from(now_ms()).unwrap_or(0);
    let seq = RULE_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut seed = Vec::with_capacity(20);
    seed.extend_from_slice(&ts.to_le_bytes());
    seed.extend_from_slice(&seq.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    let digest = blake3::hash(&seed);
    format!("rule-{}", eagle_style_id(ts, digest.as_bytes()))
}

fn rules_dir(state: &DaemonState) -> Result<PathBuf, ApiError> {
    state
        .uploads_parent()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "data directory is not configured for auto-filing rules",
            )
        })
}

fn map_core_err(err: PhoenixError) -> ApiError {
    match err {
        PhoenixError::InvalidInput(msg) => ApiError::bad_request(msg),
        PhoenixError::NotFound(msg) => ApiError::not_found(msg),
        PhoenixError::Unauthorized(msg) => ApiError::forbidden(msg),
        other => storage(other),
    }
}

/// Resolves a folder identifier (Eagle ID first, then numeric ID/name) to `(FolderId, canonical_eagle_id)`.
fn resolve_folder_entry(db: &PhoenixDb, raw: &str) -> Result<Option<(FolderId, String)>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let by_eagle: Option<(u32, Option<String>)> = db
        .conn()
        .query_row(
            "SELECT id, eagle_id FROM folders WHERE eagle_id = ?1 LIMIT 1",
            [trimmed],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_err("lookup folder by eagle_id"))?;
    if let Some((id, eagle_id)) = by_eagle {
        return Ok(Some((
            FolderId(id),
            eagle_id.unwrap_or_else(|| id.to_string()),
        )));
    }
    let Some(id) = resolve_folder_id(db, trimmed)? else {
        return Ok(None);
    };
    let eagle_id: Option<String> = db
        .conn()
        .query_row("SELECT eagle_id FROM folders WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .optional()
        .map_err(sql_err("read folder eagle_id"))?
        .flatten();
    Ok(Some((
        FolderId(id),
        eagle_id.unwrap_or_else(|| id.to_string()),
    )))
}

/// Verifies every `AddToFolder` target in `rule` exists and is NOT password-protected.
/// Canonicalizes each `folder_id` to the folder's Eagle ID when available.
fn validate_and_canonicalize_rule_folders(
    state: &DaemonState,
    db: &PhoenixDb,
    rule: &mut AutoFilingRule,
) -> Result<(), ApiError> {
    let locked = state.locked_folder_set_for(db, None).map_err(storage)?;
    for action in &mut rule.actions {
        if let RuleAction::AddToFolder { folder_id } = action {
            let Some((fid, canonical)) = resolve_folder_entry(db, folder_id)? else {
                return Err(ApiError::bad_request(format!(
                    "target folder `{folder_id}` not found"
                )));
            };
            if locked.contains(&fid) {
                return Err(ApiError::forbidden(FORBID_LOCKED_FOLDER));
            }
            *folder_id = canonical;
        }
    }
    Ok(())
}

/// Reads, parses, and evaluates persisted enabled auto-filing rules for a newly captured/uploaded
/// item **without** touching SQLite or acquiring any database lock.
///
/// If the rules JSON file cannot be read, logs a warning and returns an empty plan so captures
/// are not blocked.
pub(crate) fn evaluate_capture_rules_unlocked(
    state: &DaemonState,
    input: &ItemInput,
) -> FilingPlan {
    let Some(dir) = state.uploads_parent() else {
        return FilingPlan::default();
    };
    let rules = match load_rules(dir) {
        Ok(rules) => rules,
        Err(err) => {
            tracing::warn!(error = %err, "skipping auto-filing rules on capture");
            return FilingPlan::default();
        }
    };
    if rules.is_empty() {
        return FilingPlan::default();
    }
    evaluate_rules(&rules, input)
}

/// Validates and resolves a pre-evaluated [`FilingPlan`] under the database lock.
///
/// Fails closed if the password-locked folder set cannot be read, discards the entire plan
/// whenever `destination_folder` is password-protected (or a descendant of one, ignoring session
/// unlocks), and never adds items into password-protected folders.
pub(crate) fn resolve_capture_plan(
    state: &DaemonState,
    db: &PhoenixDb,
    destination_folder: Option<FolderId>,
    plan: FilingPlan,
) -> (FilingPlan, Vec<FolderId>) {
    if plan.is_empty() {
        return (plan, Vec::new());
    }
    let locked = match state.locked_folder_set_for(db, None) {
        Ok(set) => set,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "skipping auto-filing on capture: failed to inspect password-locked folders"
            );
            return (FilingPlan::default(), Vec::new());
        }
    };
    if destination_folder.is_some_and(|fid| locked.contains(&fid)) {
        return (FilingPlan::default(), Vec::new());
    }
    let mut resolved_folders = Vec::new();
    for folder_key in &plan.add_folders {
        if let Ok(Some((fid, _))) = resolve_folder_entry(db, folder_key)
            && !locked.contains(&fid)
            && !resolved_folders.contains(&fid)
        {
            resolved_folders.push(fid);
        }
    }
    (plan, resolved_folders)
}

fn parse_rule_payload(body: &Value, allow_generate_id: bool) -> Result<AutoFilingRule, ApiError> {
    let mut raw = body.get("rule").unwrap_or(body).clone();
    let obj = raw
        .as_object_mut()
        .ok_or_else(|| ApiError::bad_request("rule must be a JSON object"))?;
    let missing_id = match obj.get("id") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) if s.is_empty() => true,
        _ => false,
    };
    if missing_id && allow_generate_id {
        obj.insert("id".to_string(), Value::String(generate_rule_id()));
    }
    serde_json::from_value::<AutoFilingRule>(raw)
        .map_err(|err| ApiError::bad_request(format!("invalid auto-filing rule: {err}")))
}

fn resolve_target_rules(
    state: &DaemonState,
    body: &Value,
) -> Result<Vec<AutoFilingRule>, ApiError> {
    if let Some(raw_rule) = body.get("rule").filter(|v| !v.is_null()) {
        let mut rule = parse_rule_payload(raw_rule, true)?;
        validate_rule(&rule).map_err(map_core_err)?;
        // Explicit single-rule preview/apply evaluates the rule even if its enabled flag is false.
        rule.enabled = true;
        return Ok(vec![rule]);
    }
    let dir = rules_dir(state)?;
    let rules = load_rules(&dir).map_err(map_core_err)?;
    if let Some(rule_id) = body
        .get("ruleId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut found = rules.into_iter().find(|r| r.id == rule_id).ok_or_else(|| {
            ApiError::not_found(format!("auto-filing rule `{rule_id}` not found"))
        })?;
        found.enabled = true;
        return Ok(vec![found]);
    }
    Ok(rules)
}

struct ScannedItem {
    id: ItemId,
    eagle_id: String,
    input: ItemInput,
    folders: HashSet<FolderId>,
}

struct EffectiveItemPlan {
    item_id: ItemId,
    eagle_id: String,
    name: String,
    matched_rule_ids: Vec<String>,
    add_tags: Vec<String>,
    add_folders: Vec<(FolderId, String)>,
    set_star: Option<u8>,
    set_favourite: Option<bool>,
}

struct EvaluationBatch {
    scanned_count: usize,
    skipped_locked_folders: usize,
    matches: Vec<EffectiveItemPlan>,
}

/// Loads all non-trashed, unprotected items along with only the tag/folder memberships referenced
/// by active `rules` (skipping unreferenced join tables completely) and evaluates `rules`.
fn evaluate_library(
    state: &DaemonState,
    db: &PhoenixDb,
    rules: &[AutoFilingRule],
) -> Result<EvaluationBatch, ApiError> {
    let req = scan_requirements(rules);
    let locked_folders = state.locked_folder_set_for(db, None).map_err(storage)?;

    if !req.has_active_rules {
        let scanned_count: usize = if locked_folders.is_empty() {
            db.conn()
                .query_row(
                    "SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NULL",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(sql_err("count items"))?
                .max(0) as usize
        } else {
            let locked_json =
                serde_json::to_string(&locked_folders.iter().map(|f| f.0).collect::<Vec<_>>())
                    .map_err(|e| ApiError::internal(format!("serialize locked folders: {e}")))?;
            db.conn()
                .query_row(
                    "SELECT COUNT(*) FROM items i
                     WHERE i.trashed_at_ms IS NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM item_folders if_
                           WHERE if_.item_id = i.id
                             AND if_.folder_id IN (SELECT value FROM json_each(?1))
                       )",
                    [locked_json],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(sql_err("count unprotected items"))?
                .max(0) as usize
        };
        return Ok(EvaluationBatch {
            scanned_count,
            skipped_locked_folders: 0,
            matches: Vec::new(),
        });
    }

    // Only scan `folders` when at least one active rule has an `AddToFolder` action.
    let mut folder_by_key: HashMap<String, (FolderId, String)> = HashMap::new();
    if req.needs_folders() {
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT id, eagle_id FROM folders")
            .map_err(sql_err("prepare folders scan"))?;
        let rows = stmt
            .query_map([], |row| {
                let id: u32 = row.get(0)?;
                let eagle_id: Option<String> = row.get(1)?;
                Ok((id, eagle_id))
            })
            .map_err(sql_err("scan folders"))?;
        for row in rows {
            let (id, eagle_id) = row.map_err(sql_err("read folder row"))?;
            let fid = FolderId(id);
            let canonical = eagle_id.clone().unwrap_or_else(|| id.to_string());
            if let Some(eid) = eagle_id {
                folder_by_key.insert(eid, (fid, canonical.clone()));
            }
            folder_by_key.insert(id.to_string(), (fid, canonical));
        }
    }

    // Only scan `item_folders` for locked folders or target folders referenced by active rules,
    // using `idx_item_folders_folder`.
    let mut relevant_folder_ids: Vec<u32> = locked_folders.iter().map(|f| f.0).collect();
    if req.needs_folders() {
        for key in &req.referenced_folder_keys {
            if let Some(&(fid, _)) = folder_by_key.get(key)
                && !relevant_folder_ids.contains(&fid.0)
            {
                relevant_folder_ids.push(fid.0);
            }
        }
    }
    let mut item_folders: HashMap<u32, HashSet<FolderId>> = HashMap::new();
    if !relevant_folder_ids.is_empty() {
        let folders_json = serde_json::to_string(&relevant_folder_ids)
            .map_err(|e| ApiError::internal(format!("serialize relevant folders: {e}")))?;
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT item_id, folder_id FROM item_folders
                 WHERE folder_id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(sql_err("prepare item_folders scan"))?;
        let rows = stmt
            .query_map([folders_json], |row| {
                Ok((row.get::<_, u32>(0)?, FolderId(row.get(1)?)))
            })
            .map_err(sql_err("scan item_folders"))?;
        for row in rows {
            let (item_id, folder_id) = row.map_err(sql_err("read item_folder row"))?;
            item_folders.entry(item_id).or_default().insert(folder_id);
        }
    }

    // Only scan `tags` and `item_tags` when active rules inspect or add tags, filtering
    // `item_tags` to referenced tag IDs via `idx_item_tags_tag`.
    let mut item_tags: HashMap<u32, Vec<String>> = HashMap::new();
    if req.needs_tags() {
        let mut matched_tag_names: HashMap<u32, String> = HashMap::new();
        {
            let mut stmt = db
                .conn()
                .prepare_cached("SELECT id, name FROM tags")
                .map_err(sql_err("prepare tags scan"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(sql_err("scan tags"))?;
            for row in rows {
                let (tag_id, tag_name) = row.map_err(sql_err("read tag row"))?;
                if req
                    .referenced_tags_lower
                    .contains(&tag_name.trim().to_lowercase())
                {
                    matched_tag_names.insert(tag_id, tag_name);
                }
            }
        }
        if !matched_tag_names.is_empty() {
            let tag_ids_json =
                serde_json::to_string(&matched_tag_names.keys().copied().collect::<Vec<_>>())
                    .map_err(|e| ApiError::internal(format!("serialize tag ids: {e}")))?;
            let mut stmt = db
                .conn()
                .prepare_cached(
                    "SELECT item_id, tag_id FROM item_tags
                     WHERE suggested = 0
                       AND tag_id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(sql_err("prepare item_tags scan"))?;
            let rows = stmt
                .query_map([tag_ids_json], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
                })
                .map_err(sql_err("scan item_tags"))?;
            for row in rows {
                let (item_id, tag_id) = row.map_err(sql_err("read item_tag row"))?;
                if let Some(tag_name) = matched_tag_names.get(&tag_id) {
                    item_tags.entry(item_id).or_default().push(tag_name.clone());
                }
            }
        }
    }

    // Stream all non-trashed items in deterministic ID order.
    let mut items: Vec<ScannedItem> = Vec::new();
    {
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT id, eagle_id, name, ext, kind, width, height, url, rating, favourite
                 FROM items
                 WHERE trashed_at_ms IS NULL
                 ORDER BY id ASC",
            )
            .map_err(sql_err("prepare items scan"))?;
        let rows = stmt
            .query_map([], |row| {
                let id: u32 = row.get(0)?;
                let eagle_id: String = row.get(1)?;
                let name: String = row.get(2)?;
                let ext: String = row.get(3)?;
                let kind_raw: String = row.get(4)?;
                let width: u32 = row.get(5)?;
                let height: u32 = row.get(6)?;
                let url: Option<String> = row.get(7)?;
                let rating: u8 = row.get(8)?;
                let favourite: bool = row.get(9)?;
                Ok((
                    id, eagle_id, name, ext, kind_raw, width, height, url, rating, favourite,
                ))
            })
            .map_err(sql_err("scan items"))?;
        for row in rows {
            let (id, eagle_id, name, ext, kind_raw, width, height, url, rating, favourite) =
                row.map_err(sql_err("read item row"))?;
            let folders = item_folders.remove(&id).unwrap_or_default();
            // Exclude any item that belongs to a password-protected folder (or descendant).
            if !locked_folders.is_empty() && folders.iter().any(|fid| locked_folders.contains(fid))
            {
                continue;
            }
            let tags = item_tags.remove(&id).unwrap_or_default();
            items.push(ScannedItem {
                id: ItemId(id),
                eagle_id,
                input: ItemInput {
                    name,
                    ext,
                    kind: MediaKind::from_str_or_other(&kind_raw),
                    width,
                    height,
                    url,
                    tags,
                    rating,
                    favourite,
                },
                folders,
            });
        }
    }

    let scanned_count = items.len();
    let mut skipped_locked_folders = 0usize;
    let mut matches = Vec::new();

    for item in items {
        let plan = evaluate_rules(rules, &item.input);
        if plan.matched_rule_ids.is_empty() {
            continue;
        }
        let mut add_folders = Vec::new();
        for folder_key in &plan.add_folders {
            let Some((fid, canonical)) = folder_by_key.get(folder_key) else {
                continue;
            };
            if locked_folders.contains(fid) {
                skipped_locked_folders += 1;
                continue;
            }
            if !item.folders.contains(fid) && !add_folders.iter().any(|(f, _)| f == fid) {
                add_folders.push((*fid, canonical.clone()));
            }
        }
        let has_effective_change = !plan.add_tags.is_empty()
            || !add_folders.is_empty()
            || plan.set_star.is_some()
            || plan.set_favourite.is_some();
        if !has_effective_change {
            continue;
        }
        matches.push(EffectiveItemPlan {
            item_id: item.id,
            eagle_id: item.eagle_id,
            name: item.input.name,
            matched_rule_ids: plan.matched_rule_ids,
            add_tags: plan.add_tags,
            add_folders,
            set_star: plan.set_star,
            set_favourite: plan.set_favourite,
        });
    }

    Ok(EvaluationBatch {
        scanned_count,
        skipped_locked_folders,
        matches,
    })
}

/// Ensures every tag name in `names` exists in `tags` (reusing existing tags case-insensitively
/// via `COLLATE NOCASE`, matching desktop tag reuse) and returns `name -> TagId`.
fn ensure_tags_map(
    state: &DaemonState,
    names: &HashSet<String>,
) -> Result<HashMap<String, TagId>, ApiError> {
    if names.is_empty() {
        return Ok(HashMap::new());
    }
    let mut out = HashMap::with_capacity(names.len());
    {
        let db = read_db(state)?;
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE LIMIT 1")
            .map_err(sql_err("prepare tag lookup"))?;
        for name in names {
            if let Some(id) = stmt
                .query_row([name.as_str()], |row| row.get::<_, u32>(0))
                .optional()
                .map_err(sql_err("read tag id"))?
            {
                out.insert(name.clone(), TagId(id));
            }
        }
    }
    let missing: Vec<&String> = names.iter().filter(|n| !out.contains_key(*n)).collect();
    if missing.is_empty() {
        return Ok(out);
    }
    let mut db = lock_db_writable(state)?;
    let tx = db
        .conn_mut()
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(sql_err("begin auto-filing tag transaction"))?;
    {
        let mut lookup = tx
            .prepare_cached("SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE LIMIT 1")
            .map_err(sql_err("prepare recheck tag id"))?;
        let mut insert = tx
            .prepare_cached("INSERT OR IGNORE INTO tags (name, group_id) VALUES (?1, NULL)")
            .map_err(sql_err("prepare insert auto-filing tag"))?;
        for name in missing {
            if let Some(existing_id) = lookup
                .query_row([name.as_str()], |row| row.get::<_, u32>(0))
                .optional()
                .map_err(sql_err("recheck tag id"))?
            {
                out.insert(name.clone(), TagId(existing_id));
                continue;
            }
            insert
                .execute([name.as_str()])
                .map_err(sql_err("insert auto-filing tag"))?;
            let id: u32 = lookup
                .query_row([name.as_str()], |row| row.get(0))
                .map_err(sql_err("read inserted tag id"))?;
            out.insert(name.clone(), TagId(id));
        }
    }
    tx.commit()
        .map_err(sql_err("commit auto-filing tag transaction"))?;
    Ok(out)
}

/// `GET /api/rules/list`
pub async fn rules_list(State(state): State<DaemonState>) -> Response {
    run_json(move || {
        let dir = rules_dir(&state)?;
        let _guard = state
            .rules_lock
            .lock()
            .map_err(|_| ApiError::internal("rules lock poisoned"))?;
        let rules = load_rules(&dir).map_err(map_core_err)?;
        Ok(json!({ "rules": rules }))
    })
    .await
}

/// `POST /api/rules/save` — creates or updates one auto-filing rule.
pub async fn rules_save(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || {
        require_writable(&state)?;
        let mut rule = parse_rule_payload(&body, true)?;
        validate_rule(&rule).map_err(map_core_err)?;
        {
            let db = read_db(&state)?;
            validate_and_canonicalize_rule_folders(&state, &db, &mut rule)?;
        }
        let dir = rules_dir(&state)?;
        let _guard = state
            .rules_lock
            .lock()
            .map_err(|_| ApiError::internal("rules lock poisoned"))?;
        let mut rules = load_rules(&dir).map_err(map_core_err)?;
        if let Some(existing) = rules.iter_mut().find(|r| r.id == rule.id) {
            *existing = rule.clone();
        } else {
            if rules.len() >= MAX_RULES {
                return Err(ApiError::bad_request(format!(
                    "auto-filing rule limit ({MAX_RULES}) reached"
                )));
            }
            rules.push(rule.clone());
        }
        validate_ruleset(&rules).map_err(map_core_err)?;
        save_rules(&dir, &rules).map_err(map_core_err)?;
        Ok(json!({
            "rule": rule,
            "rulesCount": rules.len(),
        }))
    })
    .await
}

/// `POST /api/rules/delete` — `{ id }`
pub async fn rules_delete(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || {
        require_writable(&state)?;
        let raw_id = body
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_request("id is required"))?;
        if raw_id.trim().is_empty() || raw_id != raw_id.trim() {
            return Err(ApiError::bad_request(
                "id must be non-empty without leading or trailing whitespace",
            ));
        }
        let id = raw_id.to_string();
        let dir = rules_dir(&state)?;
        let _guard = state
            .rules_lock
            .lock()
            .map_err(|_| ApiError::internal("rules lock poisoned"))?;
        let mut rules = load_rules(&dir).map_err(map_core_err)?;
        let before = rules.len();
        rules.retain(|r| r.id != id);
        if rules.len() == before {
            return Err(ApiError::not_found(format!(
                "auto-filing rule `{id}` not found"
            )));
        }
        save_rules(&dir, &rules).map_err(map_core_err)?;
        Ok(json!({
            "deleted": true,
            "id": id,
            "rulesCount": rules.len(),
        }))
    })
    .await
}

/// `POST /api/rules/preview` — `{ rule?, ruleId?, limit? }`
pub async fn rules_preview(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || {
        let limit = match body.get("limit") {
            None | Some(Value::Null) => DEFAULT_PREVIEW_LIMIT,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| ApiError::bad_request("limit must be a positive integer"))?;
                usize::try_from(raw)
                    .unwrap_or(MAX_PREVIEW_LIMIT)
                    .clamp(1, MAX_PREVIEW_LIMIT)
            }
        };
        let rules = resolve_target_rules(&state, &body)?;
        let batch = {
            let db = read_db(&state)?;
            let _snap = snapshot(&db)?;
            evaluate_library(&state, &db, &rules)?
        };
        let sample: Vec<Value> = batch
            .matches
            .iter()
            .take(limit)
            .map(|entry| {
                json!({
                    "itemId": entry.eagle_id,
                    "numericId": entry.item_id.0,
                    "name": entry.name,
                    "matchedRuleIds": entry.matched_rule_ids,
                    "addTags": entry.add_tags,
                    "addFolders": entry
                        .add_folders
                        .iter()
                        .map(|(_, eid)| eid.as_str())
                        .collect::<Vec<_>>(),
                    "setStar": entry.set_star,
                    "setFavourite": entry.set_favourite,
                })
            })
            .collect();
        Ok(json!({
            "scannedCount": batch.scanned_count,
            "matchedCount": batch.matches.len(),
            "skippedLockedFolders": batch.skipped_locked_folders,
            "sample": sample,
        }))
    })
    .await
}

/// `POST /api/rules/apply` — `{ rule?, ruleId? }`
pub async fn rules_apply(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || {
        require_writable(&state)?;
        let rules = resolve_target_rules(&state, &body)?;
        let batch = {
            let db = read_db(&state)?;
            let _snap = snapshot(&db)?;
            evaluate_library(&state, &db, &rules)?
        };
        if batch.matches.is_empty() {
            return Ok(json!({
                "changeSetId": Value::Null,
                "matchedItems": 0,
                "appliedOps": 0,
                "skippedLockedFolders": batch.skipped_locked_folders,
            }));
        }

        let mut needed_tags: HashSet<String> = HashSet::new();
        for entry in &batch.matches {
            for tag in &entry.add_tags {
                needed_tags.insert(tag.clone());
            }
        }
        let tag_ids = ensure_tags_map(&state, &needed_tags)?;
        let timestamp = now_ms();
        let mut ops: Vec<ChangeOp> = Vec::new();
        for entry in &batch.matches {
            for tag in &entry.add_tags {
                if let Some(&tag_id) = tag_ids.get(tag) {
                    ops.push(ChangeOp::AddTag {
                        item_id: entry.item_id,
                        tag_id,
                        suggested: false,
                        provenance: Provenance {
                            source: AUTO_FILING_ACTOR.to_string(),
                            updated_at_ms: timestamp,
                            confidence_bps: None,
                        },
                    });
                }
            }
            for &(folder_id, _) in &entry.add_folders {
                ops.push(ChangeOp::AddToFolder {
                    item_id: entry.item_id,
                    folder_id,
                });
            }
            if let Some(rating) = entry.set_star {
                ops.push(ChangeOp::SetRating {
                    item_id: entry.item_id,
                    rating,
                });
            }
            if let Some(favourite) = entry.set_favourite {
                ops.push(ChangeOp::SetFavourite {
                    item_id: entry.item_id,
                    favourite,
                });
            }
        }
        if ops.is_empty() {
            return Ok(json!({
                "changeSetId": Value::Null,
                "matchedItems": 0,
                "appliedOps": 0,
                "skippedLockedFolders": batch.skipped_locked_folders,
            }));
        }

        let matched_items_initial = batch.matches.len();
        let cs_id = ChangeSetId(new_change_set_id());
        let actor = if caller.trusted {
            AUTO_FILING_ACTOR
        } else {
            MOBILE_ASSISTANT_ACTOR
        };
        let change_set = ChangeSet {
            id: cs_id,
            summary: format!("Auto-filing rules ({matched_items_initial} items)"),
            actor: actor.to_string(),
            created_at_ms: timestamp,
            state: ChangeSetState::Proposed,
            ops,
        };
        let mut toctou_skipped_locked = 0usize;
        let mut final_matched_items = 0usize;
        let state_for_guard = state.clone();
        match state.apply_change_set_guarded(change_set, |db, ops| {
            filter_ops_against_locked_folders(
                &state_for_guard,
                db,
                ops,
                &mut toctou_skipped_locked,
            )?;
            final_matched_items = ops
                .iter()
                .map(ChangeOp::item_id)
                .collect::<HashSet<_>>()
                .len();
            Ok(())
        }) {
            Ok(Some(RpcResponse::ChangeSetApplied {
                epoch, applied_ops, ..
            })) => Ok(json!({
                "changeSetId": cs_id.0,
                "epoch": epoch,
                "matchedItems": final_matched_items,
                "appliedOps": applied_ops,
                "skippedLockedFolders": batch.skipped_locked_folders + toctou_skipped_locked,
            })),
            Ok(None) => Ok(json!({
                "changeSetId": Value::Null,
                "matchedItems": 0,
                "appliedOps": 0,
                "skippedLockedFolders": batch.skipped_locked_folders + toctou_skipped_locked,
            })),
            Ok(_) => Err(ApiError::internal("unexpected change-set response")),
            Err(err) => Err(storage(err)),
        }
    })
    .await
}

/// Runs under the writer DB lock right before `apply_and_stamp` to eliminate any TOCTOU window
/// between evaluating auto-filing rules and committing them: re-computes the password-protected
/// folder set (ignoring session unlocks) and strips any op targeting a locked folder or any item
/// currently belonging to a locked folder. Fails closed on any storage error.
pub(crate) fn filter_ops_against_locked_folders(
    state: &DaemonState,
    db: &PhoenixDb,
    ops: &mut Vec<ChangeOp>,
    skipped_locked_folders: &mut usize,
) -> phoenix_core::Result<()> {
    let locked_ids = state.locked_folder_ids_for(db, None)?;
    if locked_ids.is_empty() || ops.is_empty() {
        return Ok(());
    }
    let touched_items: Vec<ItemId> = ops.iter().map(ChangeOp::item_id).collect();
    let locked_items = db.locked_item_ids_among(&touched_items, &locked_ids)?;
    let locked: HashSet<FolderId> = locked_ids.into_iter().collect();
    ops.retain(|op| {
        if locked_items.contains(&op.item_id()) {
            return false;
        }
        if let ChangeOp::AddToFolder { folder_id, .. } = op
            && locked.contains(folder_id)
        {
            *skipped_locked_folders += 1;
            return false;
        }
        true
    });
    Ok(())
}
