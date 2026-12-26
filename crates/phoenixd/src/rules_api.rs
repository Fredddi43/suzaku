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
    evaluate_rules, load_rules, save_rules, validate_rule, validate_ruleset,
};
use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, FolderId, PhoenixError, Provenance, TagId,
    eagle_style_id,
};
use phoenix_db::PhoenixDb;
use phoenix_db::auto_filing::{
    AutoFilingScanReport, filter_ops_against_locked_folders_in_conn, scan_auto_filing_in_conn,
    stream_auto_filing_in_conn,
};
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

/// Streams all non-trashed, unprotected items in `db` via the shared `phoenix-db` scanner
/// (never buffering non-matching items in memory) and collects effective matches.
fn evaluate_library(
    db: &PhoenixDb,
    rules: &[AutoFilingRule],
) -> Result<AutoFilingScanReport, ApiError> {
    scan_auto_filing_in_conn(db.conn(), rules).map_err(storage)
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
        let mut sample: Vec<Value> = Vec::with_capacity(limit.min(DEFAULT_PREVIEW_LIMIT));
        let stats = {
            let db = read_db(&state)?;
            let _snap = snapshot(&db)?;
            stream_auto_filing_in_conn(db.conn(), &rules, |entry| {
                if sample.len() < limit {
                    sample.push(json!({
                        "itemId": entry.eagle_id,
                        "numericId": entry.item_id.0,
                        "name": entry.name,
                        "matchedRuleIds": entry.matched_rule_ids,
                        "addTags": entry.add_tags,
                        "addFolders": entry
                            .add_folders
                            .iter()
                            .map(|f| f.canonical_id.as_str())
                            .collect::<Vec<_>>(),
                        "setStar": entry.set_star,
                        "setFavourite": entry.set_favourite,
                    }));
                }
            })
            .map_err(storage)?
        };
        Ok(json!({
            "scannedCount": stats.scanned_count,
            "matchedCount": stats.matched_count,
            "skippedLockedFolders": stats.skipped_locked_folders,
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
            evaluate_library(&db, &rules)?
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
            for folder in &entry.add_folders {
                ops.push(ChangeOp::AddToFolder {
                    item_id: entry.item_id,
                    folder_id: folder.folder_id,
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
        match state.apply_change_set_guarded(change_set, |db, ops| {
            filter_ops_against_locked_folders(db, ops, &mut toctou_skipped_locked)?;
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
/// between evaluating auto-filing rules and committing them, delegating to the shared privacy
/// filter in `phoenix-db`.
pub(crate) fn filter_ops_against_locked_folders(
    db: &PhoenixDb,
    ops: &mut Vec<ChangeOp>,
    skipped_locked_folders: &mut usize,
) -> phoenix_core::Result<()> {
    filter_ops_against_locked_folders_in_conn(db.conn(), ops, skipped_locked_folders)
}
