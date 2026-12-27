//! ChangeSet execution, 90-day rolling `op_log` + orphan `change_sets` pruning, and atomic undo
//! (D3, D12, D16, D17).

use std::collections::{HashMap, HashSet};

use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ContentRating, FolderId, ItemId, OpLogEntry, PhoenixError,
    Provenance, Result, TagId, clamp_rating,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::PhoenixDb;

pub struct OpOutcome {
    pub count: u32,
    pub modified: Vec<(ItemId, i64)>,
}

/// Compact integrity marker stored in `change_sets.ops_json` for newly applied change sets
/// instead of duplicating the full forward operation array from `op_log.forward_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AppliedOpsReceipt {
    v: u8,
    count: usize,
    blake3: String,
}

enum StoredOpsJson {
    Compact(AppliedOpsReceipt),
    Legacy(Vec<ChangeOp>),
}

fn compute_forward_digest<'a>(forward_jsons: impl Iterator<Item = &'a str>) -> String {
    let mut hasher = blake3::Hasher::new();
    for raw in forward_jsons {
        hasher.update(&(raw.len() as u64).to_le_bytes());
        hasher.update(raw.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

fn parse_stored_ops_json(raw: &str) -> Result<StoredOpsJson> {
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') {
        let receipt: AppliedOpsReceipt = serde_json::from_str(trimmed)
            .map_err(|e| PhoenixError::Storage(format!("decode change set receipt: {e}")))?;
        if receipt.v != 1 {
            return Err(PhoenixError::Storage(format!(
                "unsupported change set receipt version {}",
                receipt.v
            )));
        }
        Ok(StoredOpsJson::Compact(receipt))
    } else {
        let ops: Vec<ChangeOp> = serde_json::from_str(trimmed)
            .map_err(|e| PhoenixError::Storage(format!("decode change set ops: {e}")))?;
        Ok(StoredOpsJson::Legacy(ops))
    }
}

/// Reconstructs the forward operations of a recorded change set (empty when unknown).
///
/// Applied change sets written with the compact `ops_json` integrity marker reconstruct their
/// forward operations from `op_log.forward_json` ordered by `seq ASC` (and verify the stored
/// count and BLAKE3 digest). Legacy applied rows and `proposed` rows fall back to decoding the
/// JSON array stored in `change_sets.ops_json`.
pub fn read_change_set_ops(conn: &Connection, id: ChangeSetId) -> Result<Vec<ChangeOp>> {
    let change_set_id = id_to_i64(id.0)?;
    let ops_json: Option<String> = conn
        .prepare_cached("SELECT ops_json FROM change_sets WHERE id = ?1")
        .and_then(|mut s| s.query_row([change_set_id], |row| row.get(0)).optional())
        .map_err(|e| PhoenixError::Storage(format!("read change set ops: {e}")))?;
    let Some(raw) = ops_json else {
        return Ok(Vec::new());
    };
    match parse_stored_ops_json(&raw)? {
        StoredOpsJson::Legacy(ops) => Ok(ops),
        StoredOpsJson::Compact(receipt) => {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT forward_json FROM op_log WHERE change_set_id = ?1 ORDER BY seq ASC",
                )
                .map_err(|e| PhoenixError::Storage(format!("prepare op_log forward query: {e}")))?;
            let read_error = |e| PhoenixError::Storage(format!("read op_log forward row: {e}"));
            let mut rows = stmt.query([change_set_id]).map_err(read_error)?;
            let mut hasher = blake3::Hasher::new();
            let mut ops = Vec::with_capacity(receipt.count);
            while let Some(row) = rows.next().map_err(read_error)? {
                let fwd: String = row.get(0).map_err(read_error)?;
                hasher.update(&(fwd.len() as u64).to_le_bytes());
                hasher.update(fwd.as_bytes());
                let op: ChangeOp = serde_json::from_str(&fwd)
                    .map_err(|e| PhoenixError::Storage(format!("decode forward op: {e}")))?;
                ops.push(op);
            }
            if ops.len() != receipt.count || hasher.finalize().to_hex().as_str() != receipt.blake3 {
                return Err(invalid_history());
            }
            Ok(ops)
        }
    }
}

pub trait OpLogRepository {
    fn apply_change_set(&mut self, change_set: &ChangeSet, device_id: &str) -> Result<u32> {
        Ok(self.apply_and_stamp(change_set, device_id)?.count)
    }
    fn undo_change_set(&mut self, id: ChangeSetId, device_id: &str) -> Result<u32> {
        Ok(self.undo_and_stamp(id, device_id)?.count)
    }
    fn apply_and_stamp(&mut self, change_set: &ChangeSet, device_id: &str) -> Result<OpOutcome>;
    fn undo_and_stamp(&mut self, id: ChangeSetId, device_id: &str) -> Result<OpOutcome>;
    fn list_op_log_since(&self, after_seq: u64, limit: usize) -> Result<Vec<OpLogEntry>>;
    /// Prunes `op_log` entries older than `cutoff_ms` and removes unreferenced `change_sets`.
    fn prune_op_log_before(&mut self, cutoff_ms: i64) -> Result<u64>;
}

impl OpLogRepository for PhoenixDb {
    fn apply_and_stamp(&mut self, change_set: &ChangeSet, device_id: &str) -> Result<OpOutcome> {
        validate_device_id(device_id)?;
        let change_set_id = id_to_i64(change_set.id.0)?;

        let mut forward_jsons = Vec::with_capacity(change_set.ops.len());
        let mut hasher = blake3::Hasher::new();
        for op in &change_set.ops {
            let fwd = serde_json::to_string(op)
                .map_err(|e| PhoenixError::Storage(format!("serialize forward op: {e}")))?;
            hasher.update(&(fwd.len() as u64).to_le_bytes());
            hasher.update(fwd.as_bytes());
            forward_jsons.push(fwd);
        }
        let receipt = AppliedOpsReceipt {
            v: 1,
            count: change_set.ops.len(),
            blake3: hasher.finalize().to_hex().to_string(),
        };
        let ops_json = serde_json::to_string(&receipt)
            .map_err(|e| PhoenixError::Storage(format!("serialize change set receipt: {e}")))?;

        let tx = begin(self.conn_mut())?;

        let existing_state: Option<String> = tx
            .prepare_cached("SELECT state FROM change_sets WHERE id = ?1")
            .and_then(|mut s| s.query_row([change_set_id], |row| row.get(0)).optional())
            .map_err(|e| PhoenixError::Storage(format!("read change set state: {e}")))?;
        if let Some(state) = existing_state
            && state != "proposed"
        {
            return Err(PhoenixError::InvalidInput(format!(
                "change set {} has already been recorded with state `{state}`",
                change_set.id.0
            )));
        }

        tx.prepare_cached(
            "INSERT INTO change_sets (id, summary, actor, created_at_ms, state, ops_json)
             VALUES (?1, ?2, ?3, ?4, 'applied', ?5)
             ON CONFLICT(id) DO UPDATE SET
                 summary = excluded.summary,
                 actor = excluded.actor,
                 created_at_ms = excluded.created_at_ms,
                 state = excluded.state,
                 ops_json = excluded.ops_json",
        )
        .and_then(|mut s| {
            s.execute(params![
                change_set_id,
                change_set.summary,
                change_set.actor,
                change_set.created_at_ms,
                ops_json,
            ])
        })
        .map_err(|e| PhoenixError::Storage(format!("persist change set: {e}")))?;

        if !change_set.ops.is_empty() {
            let runs = split_into_runs(change_set.ops.len(), |i| &change_set.ops[i]);
            let mut inverse_jsons = Vec::with_capacity(change_set.ops.len());
            for run in runs {
                if run.batchable && run.len() >= 2 {
                    let batch_ops: Vec<BatchOpRef<'_>> = (run.start..run.end)
                        .map(|i| BatchOpRef {
                            op: &change_set.ops[i],
                            restore: None,
                            timestamp_ms: change_set.created_at_ms,
                        })
                        .collect();
                    let inverses = apply_ops_batch(&tx, &batch_ops, Direction::Forward)?;
                    for stored_inverse in inverses {
                        let inv = serde_json::to_string(&stored_inverse).map_err(|e| {
                            PhoenixError::Storage(format!("serialize inverse op: {e}"))
                        })?;
                        inverse_jsons.push(inv);
                    }
                } else {
                    for op in &change_set.ops[run.start..run.end] {
                        let restore = capture_restore_meta(&tx, op)?;
                        let inverse = apply_op(
                            &tx,
                            op,
                            Some(&restore),
                            change_set.created_at_ms,
                            Direction::Forward,
                        )?;
                        let stored_inverse = StoredInverse {
                            op: inverse,
                            restore,
                        };
                        let inv = serde_json::to_string(&stored_inverse).map_err(|e| {
                            PhoenixError::Storage(format!("serialize inverse op: {e}"))
                        })?;
                        inverse_jsons.push(inv);
                    }
                }
            }

            if change_set.ops.len() == 1 {
                tx.prepare_cached(
                    "INSERT INTO op_log (change_set_id, timestamp_ms, device_id, forward_json, inverse_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .and_then(|mut s| {
                    s.execute(params![
                        change_set_id,
                        change_set.created_at_ms,
                        device_id,
                        &forward_jsons[0],
                        &inverse_jsons[0],
                    ])
                })
                .map_err(|e| PhoenixError::Storage(format!("append op_log entry: {e}")))?;
            } else {
                let log_pairs: Vec<[&str; 2]> = forward_jsons
                    .iter()
                    .zip(inverse_jsons.iter())
                    .map(|(f, inv)| [f.as_str(), inv.as_str()])
                    .collect();
                let log_json = serde_json::to_string(&log_pairs)
                    .map_err(|e| PhoenixError::Storage(format!("encode op_log batch: {e}")))?;
                tx.prepare_cached(
                    "INSERT INTO op_log (change_set_id, timestamp_ms, device_id, forward_json, inverse_json)
                     SELECT ?1, ?2, ?3, json_extract(value, '$[0]'), json_extract(value, '$[1]')
                     FROM json_each(?4) ORDER BY key ASC",
                )
                .and_then(|mut s| {
                    s.execute(params![
                        change_set_id,
                        change_set.created_at_ms,
                        device_id,
                        log_json,
                    ])
                })
                .map_err(|e| PhoenixError::Storage(format!("append op_log batch: {e}")))?;
            }
        }

        let outcome = finish_ops(&tx, change_set.ops.iter())?;
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit change set: {e}")))?;
        Ok(outcome)
    }

    fn undo_and_stamp(&mut self, id: ChangeSetId, device_id: &str) -> Result<OpOutcome> {
        validate_device_id(device_id)?;
        let change_set_id = id_to_i64(id.0)?;
        let tx = begin(self.conn_mut())?;

        let record: Option<(String, Option<String>)> = tx
            .prepare_cached(
                "SELECT state, CASE WHEN actor IN ('assistant','mobile-assistant') THEN ops_json END
                 FROM change_sets WHERE id = ?1",
            )
            .and_then(|mut s| {
                s.query_row([change_set_id], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()
            })
            .map_err(|e| PhoenixError::Storage(format!("read change set state: {e}")))?;
        let (state, receipt) =
            record.ok_or_else(|| PhoenixError::NotFound(format!("change set {}", id.0)))?;
        match state.as_str() {
            "undone" => {
                return Err(PhoenixError::InvalidInput(format!(
                    "change set {} has already been undone",
                    id.0
                )));
            }
            "applied" => {}
            other => {
                return Err(PhoenixError::InvalidInput(format!(
                    "change set {} cannot be undone from state `{other}`",
                    id.0
                )));
            }
        }

        let expected = receipt
            .as_deref()
            .map(parse_stored_ops_json)
            .transpose()
            .map_err(|e| match e {
                PhoenixError::Storage(msg) => {
                    PhoenixError::Storage(format!("decode assistant receipt: {msg}"))
                }
                other => other,
            })?;
        let (entries, assistant_ops) = read_inverse_entries(&tx, change_set_id, expected.as_ref())?;
        if let Some(ops) = assistant_ops {
            preflight_assistant(&tx, ops, &entries)?;
        }

        let runs = split_into_runs(entries.len(), |i| &entries[i].inverse.op);
        for run in runs {
            if run.batchable && run.len() >= 2 {
                let batch_ops: Vec<BatchOpRef<'_>> = (run.start..run.end)
                    .map(|i| BatchOpRef {
                        op: &entries[i].inverse.op,
                        restore: Some(&entries[i].inverse.restore),
                        timestamp_ms: entries[i].timestamp_ms,
                    })
                    .collect();
                apply_ops_batch(&tx, &batch_ops, Direction::Undo)?;
            } else {
                for entry in &entries[run.start..run.end] {
                    apply_op(
                        &tx,
                        &entry.inverse.op,
                        Some(&entry.inverse.restore),
                        entry.timestamp_ms,
                        Direction::Undo,
                    )?;
                }
            }
        }

        tx.prepare_cached("UPDATE change_sets SET state = 'undone' WHERE id = ?1")
            .and_then(|mut s| s.execute([change_set_id]))
            .map_err(|e| PhoenixError::Storage(format!("mark change set undone: {e}")))?;

        let outcome = finish_ops(&tx, entries.iter().map(|entry| &entry.inverse.op))?;
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit undo: {e}")))?;
        Ok(outcome)
    }

    fn list_op_log_since(&self, after_seq: u64, limit: usize) -> Result<Vec<OpLogEntry>> {
        let after_seq = id_to_i64(after_seq)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut stmt = self
            .conn()
            .prepare(
                "SELECT seq, change_set_id, timestamp_ms, device_id, forward_json, inverse_json
                 FROM op_log WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
            )
            .map_err(|e| PhoenixError::Storage(format!("prepare op_log query: {e}")))?;

        let rows = stmt
            .query_map(params![after_seq, limit], |row| {
                Ok(RawOpLogRow {
                    seq: row.get(0)?,
                    change_set_id: row.get(1)?,
                    timestamp_ms: row.get(2)?,
                    device_id: row.get(3)?,
                    forward_json: row.get(4)?,
                    inverse_json: row.get(5)?,
                })
            })
            .map_err(|e| PhoenixError::Storage(format!("query op_log: {e}")))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| PhoenixError::Storage(format!("read op_log row: {e}")))?;

        rows.into_iter().map(decode_entry).collect()
    }

    fn prune_op_log_before(&mut self, cutoff_ms: i64) -> Result<u64> {
        let tx = begin(self.conn_mut())?;
        let deleted = tx
            .execute("DELETE FROM op_log WHERE timestamp_ms < ?1", [cutoff_ms])
            .map_err(|e| PhoenixError::Storage(format!("prune op_log: {e}")))?;
        tx.execute(
            "DELETE FROM change_sets
             WHERE NOT EXISTS (SELECT 1 FROM op_log WHERE op_log.change_set_id = change_sets.id)",
            [],
        )
        .map_err(|e| PhoenixError::Storage(format!("prune orphaned change sets: {e}")))?;
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit prune: {e}")))?;
        Ok(deleted as u64)
    }
}

struct RawOpLogRow {
    seq: i64,
    change_set_id: i64,
    timestamp_ms: i64,
    device_id: String,
    forward_json: String,
    inverse_json: String,
}

/// Extra pre-image data that `ChangeOp` cannot express (folder position, trash timestamp).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct RestoreMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder_position: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trashed_at_ms: Option<i64>,
}

/// Inverse op plus the metadata needed to restore the pre-image exactly.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredInverse {
    op: ChangeOp,
    #[serde(flatten)]
    restore: RestoreMeta,
}

impl StoredInverse {
    fn plain(op: ChangeOp) -> Self {
        Self {
            op,
            restore: RestoreMeta::default(),
        }
    }
}

fn decode_stored_inverse(raw: &str) -> Result<StoredInverse> {
    if let Ok(stored) = serde_json::from_str::<StoredInverse>(raw) {
        return Ok(stored);
    }
    let op: ChangeOp = serde_json::from_str(raw)
        .map_err(|e| PhoenixError::Storage(format!("decode inverse op: {e}")))?;
    Ok(StoredInverse::plain(op))
}

fn decode_entry(raw: RawOpLogRow) -> Result<OpLogEntry> {
    let forward: ChangeOp = serde_json::from_str(&raw.forward_json)
        .map_err(|e| PhoenixError::Storage(format!("decode forward op: {e}")))?;
    let inverse = decode_stored_inverse(&raw.inverse_json)?;
    let change_set_id = u64::try_from(raw.change_set_id).map_err(|_| {
        PhoenixError::Storage(format!("negative change_set_id {}", raw.change_set_id))
    })?;
    Ok(OpLogEntry {
        seq: raw.seq as u64,
        change_set_id: ChangeSetId(change_set_id),
        timestamp_ms: raw.timestamp_ms,
        device_id: raw.device_id,
        forward,
        inverse: inverse.op,
    })
}

struct StoredEntry {
    timestamp_ms: i64,
    inverse: StoredInverse,
}

/// Loads inverses in reverse apply order (highest `seq` first) so dependent ops unwind safely.
/// When an assistant receipt is present, also validates and returns the forward ops in `seq ASC`
/// order for `preflight_assistant`.
fn read_inverse_entries(
    tx: &Transaction<'_>,
    change_set_id: i64,
    expected: Option<&StoredOpsJson>,
) -> Result<(Vec<StoredEntry>, Option<Vec<ChangeOp>>)> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT timestamp_ms, inverse_json, CASE WHEN ?2 THEN forward_json END
             FROM op_log WHERE change_set_id = ?1 ORDER BY seq DESC",
        )
        .map_err(|e| PhoenixError::Storage(format!("prepare undo op_log query: {e}")))?;
    let read_error = |e| PhoenixError::Storage(format!("read undo op_log row: {e}"));
    let mut rows = stmt
        .query(params![change_set_id, expected.is_some()])
        .map_err(read_error)?;

    let capacity = match expected {
        Some(StoredOpsJson::Legacy(ops)) => ops.len(),
        Some(StoredOpsJson::Compact(receipt)) => receipt.count,
        None => 0,
    };
    let mut entries = Vec::with_capacity(capacity);

    match expected {
        None => {
            while let Some(row) = rows.next().map_err(read_error)? {
                let raw: String = row.get(1).map_err(read_error)?;
                entries.push(StoredEntry {
                    timestamp_ms: row.get(0).map_err(read_error)?,
                    inverse: decode_stored_inverse(&raw)?,
                });
            }
            Ok((entries, None))
        }
        Some(StoredOpsJson::Legacy(expected_ops)) => {
            let mut forwards = expected_ops.iter().rev();
            while let Some(row) = rows.next().map_err(read_error)? {
                let raw_fwd: String = row.get(2).map_err(read_error)?;
                let forward: ChangeOp = serde_json::from_str(&raw_fwd)
                    .map_err(|e| PhoenixError::Storage(format!("decode forward op: {e}")))?;
                if forwards.next() != Some(&forward) {
                    return Err(invalid_history());
                }
                let raw_inv: String = row.get(1).map_err(read_error)?;
                entries.push(StoredEntry {
                    timestamp_ms: row.get(0).map_err(read_error)?,
                    inverse: decode_stored_inverse(&raw_inv)?,
                });
            }
            Ok((entries, Some(expected_ops.clone())))
        }
        Some(StoredOpsJson::Compact(receipt)) => {
            let mut forward_raws_desc = Vec::with_capacity(receipt.count);
            let mut forward_ops_desc = Vec::with_capacity(receipt.count);
            while let Some(row) = rows.next().map_err(read_error)? {
                let raw_fwd: String = row.get(2).map_err(read_error)?;
                let forward: ChangeOp = serde_json::from_str(&raw_fwd)
                    .map_err(|e| PhoenixError::Storage(format!("decode forward op: {e}")))?;
                forward_raws_desc.push(raw_fwd);
                forward_ops_desc.push(forward);
                let raw_inv: String = row.get(1).map_err(read_error)?;
                entries.push(StoredEntry {
                    timestamp_ms: row.get(0).map_err(read_error)?,
                    inverse: decode_stored_inverse(&raw_inv)?,
                });
            }
            if entries.len() != receipt.count {
                return Err(invalid_history());
            }
            let digest = compute_forward_digest(forward_raws_desc.iter().rev().map(String::as_str));
            if digest != receipt.blake3 {
                return Err(invalid_history());
            }
            forward_ops_desc.reverse();
            Ok((entries, Some(forward_ops_desc)))
        }
    }
}

// Only fields changed by Assistant proposals participate. The same actors
// also submit other operations, such as comments.
#[derive(PartialEq, Eq, Hash)]
enum AssistantField {
    Rating(ItemId),
    Favourite(ItemId),
    Tag(ItemId, TagId),
    Folder(ItemId, FolderId),
}

fn assistant_field(op: &ChangeOp) -> Option<AssistantField> {
    use AssistantField::{Favourite, Folder, Rating, Tag};
    match *op {
        ChangeOp::SetRating { item_id, .. } => Some(Rating(item_id)),
        ChangeOp::SetFavourite { item_id, .. } => Some(Favourite(item_id)),
        ChangeOp::AddTag {
            item_id, tag_id, ..
        }
        | ChangeOp::RemoveTag { item_id, tag_id } => Some(Tag(item_id, tag_id)),
        ChangeOp::AddToFolder { item_id, folder_id }
        | ChangeOp::RemoveFromFolder { item_id, folder_id } => Some(Folder(item_id, folder_id)),
        _ => None,
    }
}

fn invalid_history() -> PhoenixError {
    PhoenixError::InvalidInput("Incomplete or inconsistent undo history.".into())
}

fn assistant_conflict() -> PhoenixError {
    PhoenixError::InvalidInput(
        "An item changed after this assistant edit. The newer edit was kept.".into(),
    )
}

// Descending log sequence aligns each inverse with its forward operation.
// The last write to a field must match SQLite. Earlier writes must match
// the preimage of the next write, including when a field occurs twice.
fn preflight_assistant(
    tx: &Transaction<'_>,
    ops: Vec<ChangeOp>,
    entries: &[StoredEntry],
) -> Result<()> {
    if ops.len() != entries.len() {
        return Err(invalid_history());
    }
    let mut restored = HashMap::new();
    let mut to_check = Vec::new();
    for (op, entry) in ops.into_iter().rev().zip(entries) {
        let inverse = &entry.inverse.op;
        // Express the forward write in the same form as the next inverse.
        // Accepting a suggestion preserves the assignment's provenance.
        let written = match op {
            ChangeOp::SetRating { item_id, rating } => ChangeOp::SetRating {
                item_id,
                rating: clamp_rating(rating),
            },
            ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
                let ChangeOp::AddTag { provenance, .. } = inverse else {
                    return Err(invalid_history());
                };
                ChangeOp::AddTag {
                    item_id,
                    tag_id,
                    suggested: false,
                    provenance: provenance.clone(),
                }
            }
            other => other,
        };
        let field = assistant_field(&written);
        if field != assistant_field(inverse) {
            return Err(invalid_history());
        }
        let Some(field) = field else { continue };
        if let Some(next_inverse) = restored.insert(field, inverse) {
            if *next_inverse != written {
                return Err(invalid_history());
            }
            continue;
        }
        to_check.push(written);
    }

    match to_check.len() {
        0 => Ok(()),
        1 => check_assistant_write(tx, &to_check[0]),
        _ => check_assistant_writes_batch(tx, &to_check),
    }
}

fn check_assistant_writes_batch(tx: &Transaction<'_>, ops: &[ChangeOp]) -> Result<()> {
    let mut item_ids = Vec::new();
    let mut item_seen = HashSet::new();
    let mut tag_ids = Vec::new();
    let mut tag_seen = HashSet::new();
    let mut tag_pairs: Vec<[u32; 2]> = Vec::new();
    let mut folder_ids = Vec::new();
    let mut folder_seen = HashSet::new();
    let mut folder_pairs: Vec<[u32; 2]> = Vec::new();

    for op in ops {
        let item_id = op.item_id().0;
        if item_seen.insert(item_id) {
            item_ids.push(item_id);
        }
        match op {
            ChangeOp::AddTag {
                item_id, tag_id, ..
            } => {
                tag_pairs.push([item_id.0, tag_id.0]);
            }
            ChangeOp::RemoveTag { item_id, tag_id } => {
                if tag_seen.insert(tag_id.0) {
                    tag_ids.push(tag_id.0);
                }
                tag_pairs.push([item_id.0, tag_id.0]);
            }
            ChangeOp::AddToFolder { item_id, folder_id } => {
                folder_pairs.push([item_id.0, folder_id.0]);
            }
            ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                if folder_seen.insert(folder_id.0) {
                    folder_ids.push(folder_id.0);
                }
                folder_pairs.push([item_id.0, folder_id.0]);
            }
            ChangeOp::SetRating { .. } | ChangeOp::SetFavourite { .. } => {}
            _ => return Err(invalid_history()),
        }
    }

    // 1. Prefetch items (id, rating, favourite)
    let mut items_map: HashMap<u32, (i64, bool)> = HashMap::with_capacity(item_ids.len());
    {
        let json = serde_json::to_string(&item_ids)
            .map_err(|e| PhoenixError::Storage(format!("encode preflight item ids: {e}")))?;
        let mut stmt = tx
            .prepare_cached(
                "SELECT id, rating, favourite FROM items WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(|e| PhoenixError::Storage(format!("prepare preflight item lookup: {e}")))?;
        let rows = stmt
            .query_map([&json], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)? != 0,
                ))
            })
            .map_err(|e| PhoenixError::Storage(format!("query preflight items: {e}")))?;
        for row in rows {
            let (id, rating, favourite) =
                row.map_err(|e| PhoenixError::Storage(format!("read preflight item row: {e}")))?;
            items_map.insert(id, (rating, favourite));
        }
    }

    // 2. Prefetch tag existence (only when RemoveTag is present)
    let existing_tags = if tag_ids.is_empty() {
        HashSet::new()
    } else {
        prefetch_existing_ids(
            tx,
            "SELECT id FROM tags WHERE id IN (SELECT value FROM json_each(?1))",
            &tag_ids,
            "tag",
        )?
    };

    // 3. Prefetch tag assignments
    let tag_assignments = if tag_pairs.is_empty() {
        HashMap::new()
    } else {
        prefetch_tag_assignments(tx, &tag_pairs)?
    };

    // 4. Prefetch folder existence (only when RemoveFromFolder is present)
    let existing_folders = if folder_ids.is_empty() {
        HashSet::new()
    } else {
        prefetch_existing_ids(
            tx,
            "SELECT id FROM folders WHERE id IN (SELECT value FROM json_each(?1))",
            &folder_ids,
            "folder",
        )?
    };

    // 5. Prefetch folder memberships
    let folder_memberships = if folder_pairs.is_empty() {
        HashMap::new()
    } else {
        prefetch_folder_memberships(tx, &folder_pairs)?
    };

    for op in ops {
        let item_id = op.item_id();
        let Some(&(rating, favourite)) = items_map.get(&item_id.0) else {
            return Err(PhoenixError::NotFound(format!("item {}", item_id.0)));
        };
        let unchanged = match op {
            ChangeOp::SetRating {
                item_id,
                rating: expected_rating,
            } => {
                let current = u8::try_from(rating).map_err(|_| {
                    PhoenixError::Storage(format!("item {} has invalid rating {rating}", item_id.0))
                })?;
                current == *expected_rating
            }
            ChangeOp::SetFavourite {
                favourite: expected_fav,
                ..
            } => favourite == *expected_fav,
            ChangeOp::AddTag {
                item_id,
                tag_id,
                suggested,
                provenance,
            } => tag_assignments
                .get(&(item_id.0, tag_id.0))
                .is_some_and(|t| t.suggested == *suggested && t.provenance == *provenance),
            ChangeOp::RemoveTag { item_id, tag_id } => {
                if !existing_tags.contains(&tag_id.0) {
                    return Err(PhoenixError::NotFound(format!("tag {}", tag_id.0)));
                }
                !tag_assignments.contains_key(&(item_id.0, tag_id.0))
            }
            ChangeOp::AddToFolder { item_id, folder_id } => {
                folder_memberships.contains_key(&(item_id.0, folder_id.0))
            }
            ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                if !existing_folders.contains(&folder_id.0) {
                    return Err(PhoenixError::NotFound(format!("folder {}", folder_id.0)));
                }
                !folder_memberships.contains_key(&(item_id.0, folder_id.0))
            }
            _ => return Err(invalid_history()),
        };
        if !unchanged {
            return Err(assistant_conflict());
        }
    }
    Ok(())
}

fn check_assistant_write(tx: &Transaction<'_>, op: &ChangeOp) -> Result<()> {
    ensure_item(tx, op.item_id())?;
    let unchanged = match op {
        ChangeOp::SetRating { item_id, rating } => item_rating(tx, *item_id)? == *rating,
        ChangeOp::SetFavourite { item_id, favourite } => {
            item_flag(tx, *item_id, "favourite")? == *favourite
        }
        ChangeOp::AddTag {
            item_id,
            tag_id,
            suggested,
            provenance,
        } => tag_assignment(tx, *item_id, *tag_id)?
            .is_some_and(|t| t.suggested == *suggested && t.provenance == *provenance),
        ChangeOp::RemoveTag { item_id, tag_id } => {
            ensure_tag(tx, *tag_id)?;
            tag_assignment(tx, *item_id, *tag_id)?.is_none()
        }
        ChangeOp::AddToFolder { item_id, folder_id } => {
            folder_membership_position(tx, *item_id, *folder_id)?.is_some()
        }
        ChangeOp::RemoveFromFolder { item_id, folder_id } => {
            ensure_folder(tx, *folder_id)?;
            folder_membership_position(tx, *item_id, *folder_id)?.is_none()
        }
        _ => return Err(invalid_history()),
    };
    if !unchanged {
        return Err(assistant_conflict());
    }
    Ok(())
}

fn capture_restore_meta(tx: &Transaction<'_>, op: &ChangeOp) -> Result<RestoreMeta> {
    match op {
        ChangeOp::RemoveFromFolder { item_id, folder_id } => {
            ensure_item(tx, *item_id)?;
            ensure_folder(tx, *folder_id)?;
            Ok(RestoreMeta {
                folder_position: folder_membership_position(tx, *item_id, *folder_id)?,
                trashed_at_ms: None,
            })
        }
        ChangeOp::RestoreFromTrash { item_id } => {
            ensure_item(tx, *item_id)?;
            Ok(RestoreMeta {
                folder_position: None,
                trashed_at_ms: item_trashed_at(tx, *item_id)?,
            })
        }
        _ => Ok(RestoreMeta::default()),
    }
}

/// Whether [`apply_op`] runs a change set's op or puts back what one changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Forward,
    Undo,
}

fn apply_op(
    tx: &Transaction<'_>,
    op: &ChangeOp,
    restore: Option<&RestoreMeta>,
    timestamp_ms: i64,
    direction: Direction,
) -> Result<ChangeOp> {
    match op {
        ChangeOp::AddTag {
            item_id,
            tag_id,
            suggested,
            provenance,
        } => {
            ensure_item(tx, *item_id)?;
            ensure_tag(tx, *tag_id)?;
            let previous = tag_assignment(tx, *item_id, *tag_id)?;
            let inverse = match previous {
                Some(previous) => ChangeOp::AddTag {
                    item_id: *item_id,
                    tag_id: *tag_id,
                    suggested: previous.suggested,
                    provenance: previous.provenance,
                },
                None => ChangeOp::RemoveTag {
                    item_id: *item_id,
                    tag_id: *tag_id,
                },
            };
            tx.prepare_cached(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(item_id, tag_id) DO UPDATE SET
                     suggested = excluded.suggested,
                     source = excluded.source,
                     updated_at_ms = excluded.updated_at_ms,
                     confidence_bps = excluded.confidence_bps",
            )
            .and_then(|mut s| {
                s.execute(params![
                    item_id.0,
                    tag_id.0,
                    *suggested as i64,
                    provenance.source,
                    provenance.updated_at_ms,
                    provenance.confidence_bps,
                ])
            })
            .map_err(|e| PhoenixError::Storage(format!("add tag assignment: {e}")))?;
            Ok(inverse)
        }
        ChangeOp::RemoveTag { item_id, tag_id } => {
            ensure_item(tx, *item_id)?;
            ensure_tag(tx, *tag_id)?;
            let previous = tag_assignment(tx, *item_id, *tag_id)?;
            let inverse = match previous {
                Some(previous) => ChangeOp::AddTag {
                    item_id: *item_id,
                    tag_id: *tag_id,
                    suggested: previous.suggested,
                    provenance: previous.provenance,
                },
                None => ChangeOp::RemoveTag {
                    item_id: *item_id,
                    tag_id: *tag_id,
                },
            };
            tx.prepare_cached("DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2")
                .and_then(|mut s| s.execute(params![item_id.0, tag_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("remove tag assignment: {e}")))?;
            Ok(inverse)
        }
        ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
            ensure_item(tx, *item_id)?;
            ensure_tag(tx, *tag_id)?;
            let previous = tag_assignment(tx, *item_id, *tag_id)?.ok_or_else(|| {
                PhoenixError::NotFound(format!(
                    "tag {} is not assigned to item {}",
                    tag_id.0, item_id.0
                ))
            })?;
            tx.prepare_cached(
                "UPDATE item_tags SET suggested = 0 WHERE item_id = ?1 AND tag_id = ?2",
            )
            .and_then(|mut s| s.execute(params![item_id.0, tag_id.0]))
            .map_err(|e| PhoenixError::Storage(format!("accept suggested tag: {e}")))?;
            Ok(ChangeOp::AddTag {
                item_id: *item_id,
                tag_id: *tag_id,
                suggested: previous.suggested,
                provenance: previous.provenance,
            })
        }
        ChangeOp::AddToFolder { item_id, folder_id } => {
            ensure_item(tx, *item_id)?;
            ensure_folder(tx, *folder_id)?;
            let already_present = folder_membership_position(tx, *item_id, *folder_id)?.is_some();
            let inverse = if already_present {
                ChangeOp::AddToFolder {
                    item_id: *item_id,
                    folder_id: *folder_id,
                }
            } else {
                ChangeOp::RemoveFromFolder {
                    item_id: *item_id,
                    folder_id: *folder_id,
                }
            };
            let position = match restore.and_then(|meta| meta.folder_position) {
                Some(position) => position,
                None => tx
                    .prepare_cached(
                        "SELECT COALESCE(MAX(position) + 1, 0) FROM item_folders WHERE folder_id = ?1",
                    )
                    .and_then(|mut s| s.query_row([folder_id.0], |row| row.get(0)))
                    .map_err(|e| PhoenixError::Storage(format!("next folder position: {e}")))?,
            };
            tx.prepare_cached(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?3)
                 ON CONFLICT(item_id, folder_id) DO NOTHING",
            )
            .and_then(|mut s| s.execute(params![item_id.0, folder_id.0, position]))
            .map_err(|e| PhoenixError::Storage(format!("add item to folder: {e}")))?;
            Ok(inverse)
        }
        ChangeOp::RemoveFromFolder { item_id, folder_id } => {
            let previous_position = if direction == Direction::Forward
                && let Some(meta) = restore
            {
                meta.folder_position
            } else {
                ensure_item(tx, *item_id)?;
                ensure_folder(tx, *folder_id)?;
                folder_membership_position(tx, *item_id, *folder_id)?
            };
            let inverse = if previous_position.is_some() {
                ChangeOp::AddToFolder {
                    item_id: *item_id,
                    folder_id: *folder_id,
                }
            } else {
                ChangeOp::RemoveFromFolder {
                    item_id: *item_id,
                    folder_id: *folder_id,
                }
            };
            tx.prepare_cached("DELETE FROM item_folders WHERE item_id = ?1 AND folder_id = ?2")
                .and_then(|mut s| s.execute(params![item_id.0, folder_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("remove item from folder: {e}")))?;
            Ok(inverse)
        }
        ChangeOp::SetRating { item_id, rating } => {
            ensure_item(tx, *item_id)?;
            let previous = item_rating(tx, *item_id)?;
            tx.prepare_cached("UPDATE items SET rating = ?1 WHERE id = ?2")
                .and_then(|mut s| s.execute(params![clamp_rating(*rating), item_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("set item rating: {e}")))?;
            Ok(ChangeOp::SetRating {
                item_id: *item_id,
                rating: previous,
            })
        }
        ChangeOp::SetContentRating { item_id, rating } => {
            ensure_item(tx, *item_id)?;
            let previous = item_content_rating(tx, *item_id)?;
            tx.prepare_cached("UPDATE items SET content_rating = ?1 WHERE id = ?2")
                .and_then(|mut s| s.execute(params![rating.as_str(), item_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("set item content rating: {e}")))?;
            Ok(ChangeOp::SetContentRating {
                item_id: *item_id,
                rating: previous,
            })
        }
        ChangeOp::SetFavourite { item_id, favourite } => {
            ensure_item(tx, *item_id)?;
            let previous = item_flag(tx, *item_id, "favourite")?;
            tx.prepare_cached("UPDATE items SET favourite = ?1 WHERE id = ?2")
                .and_then(|mut s| s.execute(params![*favourite as i64, item_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("set item favourite: {e}")))?;
            Ok(ChangeOp::SetFavourite {
                item_id: *item_id,
                favourite: previous,
            })
        }
        ChangeOp::SetSeen { item_id, seen } => {
            ensure_item(tx, *item_id)?;
            let previous = item_flag(tx, *item_id, "seen")?;
            tx.prepare_cached("UPDATE items SET seen = ?1 WHERE id = ?2")
                .and_then(|mut s| s.execute(params![*seen as i64, item_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("set item seen: {e}")))?;
            Ok(ChangeOp::SetSeen {
                item_id: *item_id,
                seen: previous,
            })
        }
        ChangeOp::SetAnnotation {
            item_id,
            annotation,
        } => {
            ensure_item(tx, *item_id)?;
            let previous = item_annotation(tx, *item_id)?;
            tx.prepare_cached("UPDATE items SET annotation = ?1 WHERE id = ?2")
                .and_then(|mut s| s.execute(params![annotation.as_deref(), item_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("set item annotation: {e}")))?;
            Ok(ChangeOp::SetAnnotation {
                item_id: *item_id,
                annotation: previous,
            })
        }
        ChangeOp::RenameItem { item_id, name } => {
            ensure_item(tx, *item_id)?;
            let previous = item_name(tx, *item_id)?;
            tx.prepare_cached("UPDATE items SET name = ?1 WHERE id = ?2")
                .and_then(|mut s| s.execute(params![name, item_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("rename item: {e}")))?;
            Ok(ChangeOp::RenameItem {
                item_id: *item_id,
                name: previous,
            })
        }
        ChangeOp::MoveToTrash { item_id } => {
            ensure_item(tx, *item_id)?;
            let previous = item_trashed_at(tx, *item_id)?;
            if previous.is_some() {
                return Err(PhoenixError::InvalidInput(format!(
                    "item {} is already in the trash",
                    item_id.0
                )));
            }
            let trashed_at_ms = restore
                .and_then(|meta| meta.trashed_at_ms)
                .unwrap_or(timestamp_ms);
            tx.prepare_cached("UPDATE items SET trashed_at_ms = ?1 WHERE id = ?2")
                .and_then(|mut s| s.execute(params![trashed_at_ms, item_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("move item to trash: {e}")))?;
            Ok(ChangeOp::RestoreFromTrash { item_id: *item_id })
        }
        ChangeOp::RestoreFromTrash { item_id } => {
            let previous = if direction == Direction::Forward
                && let Some(meta) = restore
            {
                meta.trashed_at_ms
            } else {
                ensure_item(tx, *item_id)?;
                item_trashed_at(tx, *item_id)?
            };
            if previous.is_none() {
                return Err(PhoenixError::InvalidInput(format!(
                    "item {} is not in the trash",
                    item_id.0
                )));
            }
            tx.prepare_cached("UPDATE items SET trashed_at_ms = NULL WHERE id = ?1")
                .and_then(|mut s| s.execute([item_id.0]))
                .map_err(|e| PhoenixError::Storage(format!("restore item from trash: {e}")))?;
            Ok(ChangeOp::MoveToTrash { item_id: *item_id })
        }
        ChangeOp::UpsertComment { comment } => {
            // An Undo puts back a comment as it was, which may be longer than Suzaku's limit.
            let previous = if direction == Direction::Undo {
                crate::comments::restore_comment(tx, comment)?
            } else {
                crate::comments::upsert_comment(tx, comment)?
            };
            Ok(match previous {
                Some(previous) => ChangeOp::UpsertComment { comment: previous },
                None => ChangeOp::DeleteComment {
                    item_id: comment.item_id,
                    comment_id: comment.id.clone(),
                },
            })
        }
        ChangeOp::DeleteComment {
            item_id,
            comment_id,
        } => {
            let previous = crate::comments::delete_comment(tx, *item_id, comment_id)?;
            Ok(match previous {
                Some(previous) => ChangeOp::UpsertComment { comment: previous },
                None => ChangeOp::DeleteComment {
                    item_id: *item_id,
                    comment_id: comment_id.clone(),
                },
            })
        }
    }
}

struct PreviousTagAssignment {
    suggested: bool,
    provenance: Provenance,
}

fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    conn.transaction()
        .map_err(|e| PhoenixError::Storage(format!("begin transaction: {e}")))
}

fn validate_device_id(device_id: &str) -> Result<()> {
    if device_id.trim().is_empty() {
        return Err(PhoenixError::InvalidInput(
            "device_id must not be empty".into(),
        ));
    }
    Ok(())
}

fn id_to_i64(value: u64) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| PhoenixError::InvalidInput(format!("identifier {value} exceeds i64")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum BatchTargetKey {
    ItemTag(ItemId, TagId),
    ItemFolder(ItemId, FolderId),
    Rating(ItemId),
    ContentRating(ItemId),
    Favourite(ItemId),
    Seen(ItemId),
    Trash(ItemId),
}

fn batch_target_key(op: &ChangeOp) -> Option<BatchTargetKey> {
    match *op {
        ChangeOp::AddTag {
            item_id, tag_id, ..
        }
        | ChangeOp::RemoveTag { item_id, tag_id }
        | ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
            Some(BatchTargetKey::ItemTag(item_id, tag_id))
        }
        ChangeOp::AddToFolder { item_id, folder_id }
        | ChangeOp::RemoveFromFolder { item_id, folder_id } => {
            Some(BatchTargetKey::ItemFolder(item_id, folder_id))
        }
        ChangeOp::SetRating { item_id, .. } => Some(BatchTargetKey::Rating(item_id)),
        ChangeOp::SetContentRating { item_id, .. } => Some(BatchTargetKey::ContentRating(item_id)),
        ChangeOp::SetFavourite { item_id, .. } => Some(BatchTargetKey::Favourite(item_id)),
        ChangeOp::SetSeen { item_id, .. } => Some(BatchTargetKey::Seen(item_id)),
        ChangeOp::MoveToTrash { item_id } | ChangeOp::RestoreFromTrash { item_id } => {
            Some(BatchTargetKey::Trash(item_id))
        }
        ChangeOp::SetAnnotation { .. }
        | ChangeOp::RenameItem { .. }
        | ChangeOp::UpsertComment { .. }
        | ChangeOp::DeleteComment { .. } => None,
    }
}

struct OpRun {
    start: usize,
    end: usize,
    batchable: bool,
}

impl OpRun {
    fn len(&self) -> usize {
        self.end - self.start
    }
}

/// Partitions operations into maximal conflict-free runs for set-based `json_each` batching.
///
/// Operations targeting the same key (e.g. the same `(item_id, tag_id)`, `(item_id, folder_id)`,
/// or scalar field on an item) start a new run so sequential semantics are preserved exactly.
/// An `AddToFolder` after a `RemoveFromFolder` on the same `folder_id` also starts a new run so
/// `MAX(position) + 1` reflects the deletion.
fn split_into_runs<'a>(len: usize, op_at: impl Fn(usize) -> &'a ChangeOp) -> Vec<OpRun> {
    let mut runs = Vec::new();
    let mut i = 0;
    let mut seen_keys = HashSet::new();
    let mut removed_folders = HashSet::new();
    while i < len {
        let Some(first_key) = batch_target_key(op_at(i)) else {
            let start = i;
            i += 1;
            while i < len && batch_target_key(op_at(i)).is_none() {
                i += 1;
            }
            runs.push(OpRun {
                start,
                end: i,
                batchable: false,
            });
            continue;
        };

        let start = i;
        seen_keys.clear();
        removed_folders.clear();
        seen_keys.insert(first_key);
        if let ChangeOp::RemoveFromFolder { folder_id, .. } = *op_at(i) {
            removed_folders.insert(folder_id);
        }
        i += 1;
        while i < len {
            let op = op_at(i);
            let Some(key) = batch_target_key(op) else {
                break;
            };
            if seen_keys.contains(&key) {
                break;
            }
            if let ChangeOp::AddToFolder { folder_id, .. } = *op
                && removed_folders.contains(&folder_id)
            {
                break;
            }
            seen_keys.insert(key);
            if let ChangeOp::RemoveFromFolder { folder_id, .. } = *op {
                removed_folders.insert(folder_id);
            }
            i += 1;
        }
        runs.push(OpRun {
            start,
            end: i,
            batchable: true,
        });
    }
    runs
}

struct BatchOpRef<'a> {
    op: &'a ChangeOp,
    restore: Option<&'a RestoreMeta>,
    timestamp_ms: i64,
}

struct PrefetchedItem {
    rating: i64,
    content_rating: String,
    favourite: bool,
    seen: bool,
    trashed_at_ms: Option<i64>,
}

fn prefetch_existing_ids(
    tx: &Transaction<'_>,
    sql: &str,
    ids: &[u32],
    label: &str,
) -> Result<HashSet<u32>> {
    let json = serde_json::to_string(ids)
        .map_err(|e| PhoenixError::Storage(format!("encode {label} batch ids: {e}")))?;
    let mut out = HashSet::with_capacity(ids.len());
    let mut stmt = tx
        .prepare_cached(sql)
        .map_err(|e| PhoenixError::Storage(format!("prepare {label} batch lookup: {e}")))?;
    let rows = stmt
        .query_map([&json], |row| row.get::<_, u32>(0))
        .map_err(|e| PhoenixError::Storage(format!("query {label} batch lookup: {e}")))?;
    for row in rows {
        let id = row.map_err(|e| PhoenixError::Storage(format!("read {label} batch row: {e}")))?;
        out.insert(id);
    }
    Ok(out)
}

fn prefetch_tag_assignments(
    tx: &Transaction<'_>,
    pairs: &[[u32; 2]],
) -> Result<HashMap<(u32, u32), PreviousTagAssignment>> {
    let json = serde_json::to_string(pairs)
        .map_err(|e| PhoenixError::Storage(format!("encode item_tags batch pairs: {e}")))?;
    let mut out = HashMap::with_capacity(pairs.len());
    let mut stmt = tx
        .prepare_cached(
            "SELECT it.item_id, it.tag_id, it.suggested, it.source, it.updated_at_ms, it.confidence_bps
             FROM item_tags it
             JOIN json_each(?1) j
               ON it.item_id = json_extract(j.value, '$[0]')
              AND it.tag_id = json_extract(j.value, '$[1]')",
        )
        .map_err(|e| PhoenixError::Storage(format!("prepare item_tags batch lookup: {e}")))?;
    let rows = stmt
        .query_map([&json], |row| {
            let item_id: u32 = row.get(0)?;
            let tag_id: u32 = row.get(1)?;
            let suggested: i64 = row.get(2)?;
            let source: String = row.get(3)?;
            let updated_at_ms: i64 = row.get(4)?;
            let confidence_bps: Option<i64> = row.get(5)?;
            Ok((
                (item_id, tag_id),
                PreviousTagAssignment {
                    suggested: suggested != 0,
                    provenance: Provenance {
                        source,
                        updated_at_ms,
                        confidence_bps: confidence_bps
                            .map(|value| value.clamp(0, i64::from(u16::MAX)) as u16),
                    },
                },
            ))
        })
        .map_err(|e| PhoenixError::Storage(format!("query item_tags batch lookup: {e}")))?;
    for row in rows {
        let (key, val) =
            row.map_err(|e| PhoenixError::Storage(format!("read item_tags batch row: {e}")))?;
        out.insert(key, val);
    }
    Ok(out)
}

fn prefetch_folder_memberships(
    tx: &Transaction<'_>,
    pairs: &[[u32; 2]],
) -> Result<HashMap<(u32, u32), i64>> {
    let json = serde_json::to_string(pairs)
        .map_err(|e| PhoenixError::Storage(format!("encode item_folders batch pairs: {e}")))?;
    let mut out = HashMap::with_capacity(pairs.len());
    let mut stmt = tx
        .prepare_cached(
            "SELECT f.item_id, f.folder_id, f.position
             FROM item_folders f
             JOIN json_each(?1) j
               ON f.item_id = json_extract(j.value, '$[0]')
              AND f.folder_id = json_extract(j.value, '$[1]')",
        )
        .map_err(|e| PhoenixError::Storage(format!("prepare item_folders batch lookup: {e}")))?;
    let rows = stmt
        .query_map([&json], |row| {
            Ok((
                (row.get::<_, u32>(0)?, row.get::<_, u32>(1)?),
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| PhoenixError::Storage(format!("query item_folders batch lookup: {e}")))?;
    for row in rows {
        let (key, pos) =
            row.map_err(|e| PhoenixError::Storage(format!("read item_folders batch row: {e}")))?;
        out.insert(key, pos);
    }
    Ok(out)
}

fn apply_ops_batch(
    tx: &Transaction<'_>,
    batch: &[BatchOpRef<'_>],
    direction: Direction,
) -> Result<Vec<StoredInverse>> {
    let mut item_ids = Vec::new();
    let mut item_seen = HashSet::new();
    let mut tag_ids = Vec::new();
    let mut tag_seen = HashSet::new();
    let mut tag_pairs: Vec<[u32; 2]> = Vec::new();
    let mut folder_ids = Vec::new();
    let mut folder_seen = HashSet::new();
    let mut folder_pairs: Vec<[u32; 2]> = Vec::new();
    let mut max_pos_folders = Vec::new();
    let mut max_pos_seen = HashSet::new();

    let need_inverses = direction == Direction::Forward;

    for entry in batch {
        let item_id = entry.op.item_id().0;
        if item_seen.insert(item_id) {
            item_ids.push(item_id);
        }
        match entry.op {
            ChangeOp::AddTag {
                item_id, tag_id, ..
            }
            | ChangeOp::RemoveTag { item_id, tag_id } => {
                if tag_seen.insert(tag_id.0) {
                    tag_ids.push(tag_id.0);
                }
                if need_inverses {
                    tag_pairs.push([item_id.0, tag_id.0]);
                }
            }
            ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
                if tag_seen.insert(tag_id.0) {
                    tag_ids.push(tag_id.0);
                }
                tag_pairs.push([item_id.0, tag_id.0]);
            }
            ChangeOp::AddToFolder { item_id, folder_id } => {
                if folder_seen.insert(folder_id.0) {
                    folder_ids.push(folder_id.0);
                }
                if need_inverses || entry.restore.and_then(|m| m.folder_position).is_none() {
                    folder_pairs.push([item_id.0, folder_id.0]);
                }
                if entry.restore.and_then(|m| m.folder_position).is_none()
                    && max_pos_seen.insert(folder_id.0)
                {
                    max_pos_folders.push(folder_id.0);
                }
            }
            ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                if folder_seen.insert(folder_id.0) {
                    folder_ids.push(folder_id.0);
                }
                if need_inverses {
                    folder_pairs.push([item_id.0, folder_id.0]);
                }
            }
            ChangeOp::SetRating { .. }
            | ChangeOp::SetContentRating { .. }
            | ChangeOp::SetFavourite { .. }
            | ChangeOp::SetSeen { .. }
            | ChangeOp::MoveToTrash { .. }
            | ChangeOp::RestoreFromTrash { .. } => {}
            _ => unreachable!("non-batchable op passed to apply_ops_batch"),
        }
    }

    // 1. Prefetch items in one json_each query
    let mut items_map: HashMap<u32, PrefetchedItem> = HashMap::with_capacity(item_ids.len());
    {
        let json = serde_json::to_string(&item_ids)
            .map_err(|e| PhoenixError::Storage(format!("encode item batch ids: {e}")))?;
        let mut stmt = tx
            .prepare_cached(
                "SELECT id, rating, content_rating, favourite, seen, trashed_at_ms
                 FROM items WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(|e| PhoenixError::Storage(format!("prepare item batch lookup: {e}")))?;
        let rows = stmt
            .query_map([&json], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    PrefetchedItem {
                        rating: row.get(1)?,
                        content_rating: row.get(2)?,
                        favourite: row.get::<_, i64>(3)? != 0,
                        seen: row.get::<_, i64>(4)? != 0,
                        trashed_at_ms: row.get(5)?,
                    },
                ))
            })
            .map_err(|e| PhoenixError::Storage(format!("query item batch lookup: {e}")))?;
        for row in rows {
            let (id, item) =
                row.map_err(|e| PhoenixError::Storage(format!("read item batch row: {e}")))?;
            items_map.insert(id, item);
        }
    }

    // 2. Prefetch tags & tag assignments
    let existing_tags = if tag_ids.is_empty() {
        HashSet::new()
    } else {
        prefetch_existing_ids(
            tx,
            "SELECT id FROM tags WHERE id IN (SELECT value FROM json_each(?1))",
            &tag_ids,
            "tag",
        )?
    };
    let tag_assignments = if tag_pairs.is_empty() {
        HashMap::new()
    } else {
        prefetch_tag_assignments(tx, &tag_pairs)?
    };

    // 3. Prefetch folders, folder memberships, and next folder positions
    let existing_folders = if folder_ids.is_empty() {
        HashSet::new()
    } else {
        prefetch_existing_ids(
            tx,
            "SELECT id FROM folders WHERE id IN (SELECT value FROM json_each(?1))",
            &folder_ids,
            "folder",
        )?
    };
    let folder_memberships = if folder_pairs.is_empty() {
        HashMap::new()
    } else {
        prefetch_folder_memberships(tx, &folder_pairs)?
    };
    let mut next_folder_positions: HashMap<u32, i64> =
        HashMap::with_capacity(max_pos_folders.len());
    if !max_pos_folders.is_empty() {
        let json = serde_json::to_string(&max_pos_folders)
            .map_err(|e| PhoenixError::Storage(format!("encode folder max_pos ids: {e}")))?;
        let mut stmt = tx
            .prepare_cached(
                "SELECT j.value, COALESCE((SELECT MAX(position) + 1 FROM item_folders WHERE folder_id = j.value), 0)
                 FROM json_each(?1) j",
            )
            .map_err(|e| PhoenixError::Storage(format!("prepare folder max_pos lookup: {e}")))?;
        let rows = stmt
            .query_map([&json], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| PhoenixError::Storage(format!("query folder max_pos lookup: {e}")))?;
        for row in rows {
            let (folder_id, next_pos) =
                row.map_err(|e| PhoenixError::Storage(format!("read folder max_pos row: {e}")))?;
            next_folder_positions.insert(folder_id, next_pos);
        }
    }

    // 4. Validate all ops in exact order and build per-family write batches + inverses
    type AddTagRow<'a> = (u32, u32, i64, &'a str, i64, Option<u16>);
    let mut to_add_tags: Vec<AddTagRow<'_>> = Vec::new();
    let mut to_remove_tags: Vec<[u32; 2]> = Vec::new();
    let mut to_accept_tags: Vec<[u32; 2]> = Vec::new();
    let mut to_add_folders: Vec<(u32, u32, i64)> = Vec::new();
    let mut to_remove_folders: Vec<[u32; 2]> = Vec::new();
    let mut to_set_rating: Vec<(u32, u8)> = Vec::new();
    let mut to_set_content_rating: Vec<(u32, &str)> = Vec::new();
    let mut to_set_favourite: Vec<(u32, i64)> = Vec::new();
    let mut to_set_seen: Vec<(u32, i64)> = Vec::new();
    let mut to_trash: Vec<(u32, i64)> = Vec::new();
    let mut to_restore: Vec<u32> = Vec::new();
    let mut inverses = if need_inverses {
        Vec::with_capacity(batch.len())
    } else {
        Vec::new()
    };

    for entry in batch {
        let item_id = entry.op.item_id();
        let Some(item) = items_map.get(&item_id.0) else {
            return Err(PhoenixError::NotFound(format!("item {}", item_id.0)));
        };

        match entry.op {
            ChangeOp::AddTag {
                item_id,
                tag_id,
                suggested,
                provenance,
            } => {
                if !existing_tags.contains(&tag_id.0) {
                    return Err(PhoenixError::NotFound(format!("tag {}", tag_id.0)));
                }
                if need_inverses {
                    let inv_op = match tag_assignments.get(&(item_id.0, tag_id.0)) {
                        Some(previous) => ChangeOp::AddTag {
                            item_id: *item_id,
                            tag_id: *tag_id,
                            suggested: previous.suggested,
                            provenance: previous.provenance.clone(),
                        },
                        None => ChangeOp::RemoveTag {
                            item_id: *item_id,
                            tag_id: *tag_id,
                        },
                    };
                    inverses.push(StoredInverse::plain(inv_op));
                }
                to_add_tags.push((
                    item_id.0,
                    tag_id.0,
                    *suggested as i64,
                    provenance.source.as_str(),
                    provenance.updated_at_ms,
                    provenance.confidence_bps,
                ));
            }
            ChangeOp::RemoveTag { item_id, tag_id } => {
                if !existing_tags.contains(&tag_id.0) {
                    return Err(PhoenixError::NotFound(format!("tag {}", tag_id.0)));
                }
                if need_inverses {
                    let inv_op = match tag_assignments.get(&(item_id.0, tag_id.0)) {
                        Some(previous) => ChangeOp::AddTag {
                            item_id: *item_id,
                            tag_id: *tag_id,
                            suggested: previous.suggested,
                            provenance: previous.provenance.clone(),
                        },
                        None => ChangeOp::RemoveTag {
                            item_id: *item_id,
                            tag_id: *tag_id,
                        },
                    };
                    inverses.push(StoredInverse::plain(inv_op));
                }
                to_remove_tags.push([item_id.0, tag_id.0]);
            }
            ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
                if !existing_tags.contains(&tag_id.0) {
                    return Err(PhoenixError::NotFound(format!("tag {}", tag_id.0)));
                }
                let Some(previous) = tag_assignments.get(&(item_id.0, tag_id.0)) else {
                    return Err(PhoenixError::NotFound(format!(
                        "tag {} is not assigned to item {}",
                        tag_id.0, item_id.0
                    )));
                };
                if need_inverses {
                    inverses.push(StoredInverse::plain(ChangeOp::AddTag {
                        item_id: *item_id,
                        tag_id: *tag_id,
                        suggested: previous.suggested,
                        provenance: previous.provenance.clone(),
                    }));
                }
                to_accept_tags.push([item_id.0, tag_id.0]);
            }
            ChangeOp::AddToFolder { item_id, folder_id } => {
                if !existing_folders.contains(&folder_id.0) {
                    return Err(PhoenixError::NotFound(format!("folder {}", folder_id.0)));
                }
                let already_present = folder_memberships.contains_key(&(item_id.0, folder_id.0));
                if need_inverses {
                    let inv_op = if already_present {
                        ChangeOp::AddToFolder {
                            item_id: *item_id,
                            folder_id: *folder_id,
                        }
                    } else {
                        ChangeOp::RemoveFromFolder {
                            item_id: *item_id,
                            folder_id: *folder_id,
                        }
                    };
                    inverses.push(StoredInverse::plain(inv_op));
                }
                if !already_present {
                    let position = match entry.restore.and_then(|meta| meta.folder_position) {
                        Some(pos) => {
                            if let Some(next_pos) = next_folder_positions.get_mut(&folder_id.0) {
                                *next_pos = (*next_pos).max(pos + 1);
                            }
                            pos
                        }
                        None => {
                            let next_pos = next_folder_positions.entry(folder_id.0).or_insert(0);
                            let pos = *next_pos;
                            *next_pos += 1;
                            pos
                        }
                    };
                    to_add_folders.push((item_id.0, folder_id.0, position));
                }
            }
            ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                if !existing_folders.contains(&folder_id.0) {
                    return Err(PhoenixError::NotFound(format!("folder {}", folder_id.0)));
                }
                if need_inverses {
                    let previous_position =
                        folder_memberships.get(&(item_id.0, folder_id.0)).copied();
                    let inv_op = if previous_position.is_some() {
                        ChangeOp::AddToFolder {
                            item_id: *item_id,
                            folder_id: *folder_id,
                        }
                    } else {
                        ChangeOp::RemoveFromFolder {
                            item_id: *item_id,
                            folder_id: *folder_id,
                        }
                    };
                    inverses.push(StoredInverse {
                        op: inv_op,
                        restore: RestoreMeta {
                            folder_position: previous_position,
                            trashed_at_ms: None,
                        },
                    });
                }
                to_remove_folders.push([item_id.0, folder_id.0]);
            }
            ChangeOp::SetRating { item_id, rating } => {
                if need_inverses {
                    let previous = u8::try_from(item.rating).map_err(|_| {
                        PhoenixError::Storage(format!(
                            "item {} has invalid rating {}",
                            item_id.0, item.rating
                        ))
                    })?;
                    inverses.push(StoredInverse::plain(ChangeOp::SetRating {
                        item_id: *item_id,
                        rating: previous,
                    }));
                }
                to_set_rating.push((item_id.0, clamp_rating(*rating)));
            }
            ChangeOp::SetContentRating { item_id, rating } => {
                if need_inverses {
                    let previous = ContentRating::from_canonical_str(&item.content_rating)
                        .ok_or_else(|| {
                            PhoenixError::Storage(format!(
                                "unknown content_rating `{}`",
                                item.content_rating.to_ascii_lowercase()
                            ))
                        })?;
                    inverses.push(StoredInverse::plain(ChangeOp::SetContentRating {
                        item_id: *item_id,
                        rating: previous,
                    }));
                }
                to_set_content_rating.push((item_id.0, rating.as_str()));
            }
            ChangeOp::SetFavourite { item_id, favourite } => {
                if need_inverses {
                    inverses.push(StoredInverse::plain(ChangeOp::SetFavourite {
                        item_id: *item_id,
                        favourite: item.favourite,
                    }));
                }
                to_set_favourite.push((item_id.0, *favourite as i64));
            }
            ChangeOp::SetSeen { item_id, seen } => {
                if need_inverses {
                    inverses.push(StoredInverse::plain(ChangeOp::SetSeen {
                        item_id: *item_id,
                        seen: item.seen,
                    }));
                }
                to_set_seen.push((item_id.0, *seen as i64));
            }
            ChangeOp::MoveToTrash { item_id } => {
                if item.trashed_at_ms.is_some() {
                    return Err(PhoenixError::InvalidInput(format!(
                        "item {} is already in the trash",
                        item_id.0
                    )));
                }
                let trashed_at_ms = entry
                    .restore
                    .and_then(|meta| meta.trashed_at_ms)
                    .unwrap_or(entry.timestamp_ms);
                if need_inverses {
                    inverses.push(StoredInverse::plain(ChangeOp::RestoreFromTrash {
                        item_id: *item_id,
                    }));
                }
                to_trash.push((item_id.0, trashed_at_ms));
            }
            ChangeOp::RestoreFromTrash { item_id } => {
                let Some(prev_ms) = item.trashed_at_ms else {
                    return Err(PhoenixError::InvalidInput(format!(
                        "item {} is not in the trash",
                        item_id.0
                    )));
                };
                if need_inverses {
                    inverses.push(StoredInverse {
                        op: ChangeOp::MoveToTrash { item_id: *item_id },
                        restore: RestoreMeta {
                            folder_position: None,
                            trashed_at_ms: Some(prev_ms),
                        },
                    });
                }
                to_restore.push(item_id.0);
            }
            _ => unreachable!("non-batchable op passed to apply_ops_batch"),
        }
    }

    // 5. Execute 1 set-based json_each write per non-empty op family
    if !to_add_tags.is_empty() {
        let json = serde_json::to_string(&to_add_tags)
            .map_err(|e| PhoenixError::Storage(format!("encode add_tags batch: {e}")))?;
        tx.prepare_cached(
            "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
             SELECT
                 json_extract(value, '$[0]'),
                 json_extract(value, '$[1]'),
                 json_extract(value, '$[2]'),
                 json_extract(value, '$[3]'),
                 json_extract(value, '$[4]'),
                 json_extract(value, '$[5]')
             FROM json_each(?1)
             WHERE true
             ON CONFLICT(item_id, tag_id) DO UPDATE SET
                 suggested = excluded.suggested,
                 source = excluded.source,
                 updated_at_ms = excluded.updated_at_ms,
                 confidence_bps = excluded.confidence_bps",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("add tag assignments batch: {e}")))?;
    }
    if !to_remove_tags.is_empty() {
        let json = serde_json::to_string(&to_remove_tags)
            .map_err(|e| PhoenixError::Storage(format!("encode remove_tags batch: {e}")))?;
        tx.prepare_cached(
            "DELETE FROM item_tags
             WHERE (item_id, tag_id) IN (
                 SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                 FROM json_each(?1)
             )",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("remove tag assignments batch: {e}")))?;
    }
    if !to_accept_tags.is_empty() {
        let json = serde_json::to_string(&to_accept_tags)
            .map_err(|e| PhoenixError::Storage(format!("encode accept_tags batch: {e}")))?;
        tx.prepare_cached(
            "UPDATE item_tags SET suggested = 0
             WHERE (item_id, tag_id) IN (
                 SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                 FROM json_each(?1)
             )",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("accept suggested tags batch: {e}")))?;
    }
    if !to_add_folders.is_empty() {
        let json = serde_json::to_string(&to_add_folders)
            .map_err(|e| PhoenixError::Storage(format!("encode add_folders batch: {e}")))?;
        tx.prepare_cached(
            "INSERT INTO item_folders (item_id, folder_id, position)
             SELECT
                 json_extract(value, '$[0]'),
                 json_extract(value, '$[1]'),
                 json_extract(value, '$[2]')
             FROM json_each(?1)
             WHERE true
             ON CONFLICT(item_id, folder_id) DO NOTHING",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("add items to folders batch: {e}")))?;
    }
    if !to_remove_folders.is_empty() {
        let json = serde_json::to_string(&to_remove_folders)
            .map_err(|e| PhoenixError::Storage(format!("encode remove_folders batch: {e}")))?;
        tx.prepare_cached(
            "DELETE FROM item_folders
             WHERE (item_id, folder_id) IN (
                 SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                 FROM json_each(?1)
             )",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("remove items from folders batch: {e}")))?;
    }
    if !to_set_rating.is_empty() {
        let json = serde_json::to_string(&to_set_rating)
            .map_err(|e| PhoenixError::Storage(format!("encode set_rating batch: {e}")))?;
        tx.prepare_cached(
            "UPDATE items
             SET rating = v.val
             FROM (
                 SELECT json_extract(value, '$[0]') AS id, json_extract(value, '$[1]') AS val
                 FROM json_each(?1)
             ) AS v
             WHERE items.id = v.id",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("set item ratings batch: {e}")))?;
    }
    if !to_set_content_rating.is_empty() {
        let json = serde_json::to_string(&to_set_content_rating)
            .map_err(|e| PhoenixError::Storage(format!("encode set_content_rating batch: {e}")))?;
        tx.prepare_cached(
            "UPDATE items
             SET content_rating = v.val
             FROM (
                 SELECT json_extract(value, '$[0]') AS id, json_extract(value, '$[1]') AS val
                 FROM json_each(?1)
             ) AS v
             WHERE items.id = v.id",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("set item content ratings batch: {e}")))?;
    }
    if !to_set_favourite.is_empty() {
        let json = serde_json::to_string(&to_set_favourite)
            .map_err(|e| PhoenixError::Storage(format!("encode set_favourite batch: {e}")))?;
        tx.prepare_cached(
            "UPDATE items
             SET favourite = v.val
             FROM (
                 SELECT json_extract(value, '$[0]') AS id, json_extract(value, '$[1]') AS val
                 FROM json_each(?1)
             ) AS v
             WHERE items.id = v.id",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("set item favourites batch: {e}")))?;
    }
    if !to_set_seen.is_empty() {
        let json = serde_json::to_string(&to_set_seen)
            .map_err(|e| PhoenixError::Storage(format!("encode set_seen batch: {e}")))?;
        tx.prepare_cached(
            "UPDATE items
             SET seen = v.val
             FROM (
                 SELECT json_extract(value, '$[0]') AS id, json_extract(value, '$[1]') AS val
                 FROM json_each(?1)
             ) AS v
             WHERE items.id = v.id",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("set item seen batch: {e}")))?;
    }
    if !to_trash.is_empty() {
        let json = serde_json::to_string(&to_trash)
            .map_err(|e| PhoenixError::Storage(format!("encode to_trash batch: {e}")))?;
        tx.prepare_cached(
            "UPDATE items
             SET trashed_at_ms = v.val
             FROM (
                 SELECT json_extract(value, '$[0]') AS id, json_extract(value, '$[1]') AS val
                 FROM json_each(?1)
             ) AS v
             WHERE items.id = v.id",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("move items to trash batch: {e}")))?;
    }
    if !to_restore.is_empty() {
        let json = serde_json::to_string(&to_restore)
            .map_err(|e| PhoenixError::Storage(format!("encode to_restore batch: {e}")))?;
        tx.prepare_cached(
            "UPDATE items SET trashed_at_ms = NULL WHERE id IN (SELECT value FROM json_each(?1))",
        )
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| PhoenixError::Storage(format!("restore items from trash batch: {e}")))?;
    }

    Ok(inverses)
}

fn ensure_item(tx: &Transaction<'_>, item_id: ItemId) -> Result<()> {
    let exists: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)")
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("check item existence: {e}")))?;
    if exists {
        Ok(())
    } else {
        Err(PhoenixError::NotFound(format!("item {}", item_id.0)))
    }
}

fn ensure_tag(tx: &Transaction<'_>, tag_id: TagId) -> Result<()> {
    let exists: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM tags WHERE id = ?1)")
        .and_then(|mut s| s.query_row([tag_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("check tag existence: {e}")))?;
    if exists {
        Ok(())
    } else {
        Err(PhoenixError::NotFound(format!("tag {}", tag_id.0)))
    }
}

fn ensure_folder(tx: &Transaction<'_>, folder_id: FolderId) -> Result<()> {
    let exists: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM folders WHERE id = ?1)")
        .and_then(|mut s| s.query_row([folder_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("check folder existence: {e}")))?;
    if exists {
        Ok(())
    } else {
        Err(PhoenixError::NotFound(format!("folder {}", folder_id.0)))
    }
}

fn tag_assignment(
    tx: &Transaction<'_>,
    item_id: ItemId,
    tag_id: TagId,
) -> Result<Option<PreviousTagAssignment>> {
    tx.prepare_cached(
        "SELECT suggested, source, updated_at_ms, confidence_bps
         FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
    )
    .and_then(|mut s| {
        s.query_row(params![item_id.0, tag_id.0], |row| {
            let suggested: i64 = row.get(0)?;
            let source: String = row.get(1)?;
            let updated_at_ms: i64 = row.get(2)?;
            let confidence_bps: Option<i64> = row.get(3)?;
            Ok(PreviousTagAssignment {
                suggested: suggested != 0,
                provenance: Provenance {
                    source,
                    updated_at_ms,
                    confidence_bps: confidence_bps
                        .map(|value| value.clamp(0, i64::from(u16::MAX)) as u16),
                },
            })
        })
        .optional()
    })
    .map_err(|e| PhoenixError::Storage(format!("read tag assignment: {e}")))
}

fn folder_membership_position(
    tx: &Transaction<'_>,
    item_id: ItemId,
    folder_id: FolderId,
) -> Result<Option<i64>> {
    tx.prepare_cached("SELECT position FROM item_folders WHERE item_id = ?1 AND folder_id = ?2")
        .and_then(|mut s| {
            s.query_row(params![item_id.0, folder_id.0], |row| row.get(0))
                .optional()
        })
        .map_err(|e| PhoenixError::Storage(format!("read folder membership position: {e}")))
}

fn finish_ops<'a>(
    tx: &Transaction<'_>,
    ops: impl Iterator<Item = &'a ChangeOp>,
) -> Result<OpOutcome> {
    let mut op_count: usize = 0;
    let mut items = Vec::new();
    let mut item_seen = HashSet::new();
    let mut tags = Vec::new();
    let mut tag_seen = HashSet::new();
    for op in ops {
        op_count += 1;
        let item_id = op.item_id();
        if item_seen.insert(item_id) {
            items.push(item_id);
        }
        if matches!(op, ChangeOp::AddTag { .. } | ChangeOp::RemoveTag { .. })
            && tag_seen.insert(item_id)
        {
            tags.push(item_id);
        }
    }
    Ok(OpOutcome {
        count: op_count as u32,
        modified: crate::tags::finish_item_edits(tx, &items, &tags)?,
    })
}

fn item_rating(tx: &Transaction<'_>, item_id: ItemId) -> Result<u8> {
    let rating: i64 = tx
        .prepare_cached("SELECT rating FROM items WHERE id = ?1")
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("read item rating: {e}")))?;
    u8::try_from(rating).map_err(|_| {
        PhoenixError::Storage(format!("item {} has invalid rating {rating}", item_id.0))
    })
}

fn item_content_rating(tx: &Transaction<'_>, item_id: ItemId) -> Result<ContentRating> {
    let raw: String = tx
        .prepare_cached("SELECT content_rating FROM items WHERE id = ?1")
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("read item content_rating: {e}")))?;
    ContentRating::from_canonical_str(&raw).ok_or_else(|| {
        PhoenixError::Storage(format!(
            "unknown content_rating `{}`",
            raw.to_ascii_lowercase()
        ))
    })
}

fn item_flag(tx: &Transaction<'_>, item_id: ItemId, column: &str) -> Result<bool> {
    let sql = match column {
        "favourite" => "SELECT favourite FROM items WHERE id = ?1",
        "seen" => "SELECT seen FROM items WHERE id = ?1",
        other => {
            return Err(PhoenixError::Storage(format!(
                "unsupported item flag column `{other}`"
            )));
        }
    };
    let value: i64 = tx
        .prepare_cached(sql)
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("read item {column}: {e}")))?;
    Ok(value != 0)
}

fn item_annotation(tx: &Transaction<'_>, item_id: ItemId) -> Result<Option<String>> {
    tx.prepare_cached("SELECT annotation FROM items WHERE id = ?1")
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("read item annotation: {e}")))
}

fn item_name(tx: &Transaction<'_>, item_id: ItemId) -> Result<String> {
    tx.prepare_cached("SELECT name FROM items WHERE id = ?1")
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("read item name: {e}")))
}

fn item_trashed_at(tx: &Transaction<'_>, item_id: ItemId) -> Result<Option<i64>> {
    tx.prepare_cached("SELECT trashed_at_ms FROM items WHERE id = ?1")
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("read item trashed_at_ms: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::ChangeSetState;
    use rusqlite::params;

    fn seeded() -> PhoenixDb {
        let db = PhoenixDb::open_in_memory().expect("open in-memory db");
        db.conn()
            .execute_batch(
                "INSERT INTO items
                     (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                      rating, content_rating, favourite, seen, annotation, tags_text)
                 VALUES
                     (1, 'EAGLEITEM0001', 'sunset', 'jpg', 'image', 1000, 1000,
                      2, 'safe', 0, 0, NULL, ''),
                     (2, 'EAGLEITEM0002', 'moon', 'png', 'image', 2000, 2000,
                      0, 'unrated', 1, 1, 'night sky', '');
                 INSERT INTO tags (id, name, group_id) VALUES (1, 'cat', NULL), (2, 'dog', NULL);
                 INSERT INTO folders (id, eagle_id, parent_id, name, modified_at_ms, sort_order)
                 VALUES (1, 'FOLDER0000001', NULL, 'Favorites', 0, 0);",
            )
            .expect("seed db");
        db
    }

    fn seed_assignment(
        db: &PhoenixDb,
        item_id: i64,
        tag_id: i64,
        suggested: bool,
        source: &str,
        updated_at_ms: i64,
        confidence_bps: Option<i64>,
    ) {
        db.conn()
            .execute(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    item_id,
                    tag_id,
                    suggested as i64,
                    source,
                    updated_at_ms,
                    confidence_bps
                ],
            )
            .expect("seed tag assignment");
    }

    fn seed_folder_membership(db: &PhoenixDb, item_id: i64, folder_id: i64, position: i64) {
        db.conn()
            .execute(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?3)",
                params![item_id, folder_id, position],
            )
            .expect("seed folder membership");
    }

    fn change_set(id: u64, created_at_ms: i64, ops: Vec<ChangeOp>) -> ChangeSet {
        ChangeSet {
            id: ChangeSetId(id),
            summary: format!("change set {id}"),
            actor: "user".into(),
            created_at_ms,
            state: ChangeSetState::Proposed,
            ops,
        }
    }

    fn provenance(source: &str, updated_at_ms: i64, confidence_bps: Option<u16>) -> Provenance {
        Provenance {
            source: source.into(),
            updated_at_ms,
            confidence_bps,
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ItemRow {
        id: i64,
        name: String,
        rating: i64,
        content_rating: String,
        favourite: i64,
        seen: i64,
        trashed_at_ms: Option<i64>,
        annotation: Option<String>,
        tags_text: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TagLink {
        item_id: i64,
        tag_id: i64,
        suggested: i64,
        source: String,
        updated_at_ms: i64,
        confidence_bps: Option<i64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FolderLink {
        item_id: i64,
        folder_id: i64,
        position: i64,
    }

    fn item_rows(db: &PhoenixDb) -> Vec<ItemRow> {
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT id, name, rating, content_rating, favourite, seen, trashed_at_ms,
                        annotation, tags_text
                 FROM items ORDER BY id",
            )
            .expect("prepare item snapshot");
        stmt.query_map([], |row| {
            Ok(ItemRow {
                id: row.get(0)?,
                name: row.get(1)?,
                rating: row.get(2)?,
                content_rating: row.get(3)?,
                favourite: row.get(4)?,
                seen: row.get(5)?,
                trashed_at_ms: row.get(6)?,
                annotation: row.get(7)?,
                tags_text: row.get(8)?,
            })
        })
        .expect("query item snapshot")
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("read item snapshot")
    }

    fn item_row(db: &PhoenixDb, id: i64) -> ItemRow {
        item_rows(db)
            .into_iter()
            .find(|row| row.id == id)
            .expect("item row")
    }

    fn tag_links(db: &PhoenixDb) -> Vec<TagLink> {
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT item_id, tag_id, suggested, source, updated_at_ms, confidence_bps
                 FROM item_tags ORDER BY item_id, tag_id",
            )
            .expect("prepare tag snapshot");
        stmt.query_map([], |row| {
            Ok(TagLink {
                item_id: row.get(0)?,
                tag_id: row.get(1)?,
                suggested: row.get(2)?,
                source: row.get(3)?,
                updated_at_ms: row.get(4)?,
                confidence_bps: row.get(5)?,
            })
        })
        .expect("query tag snapshot")
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("read tag snapshot")
    }

    fn folder_links(db: &PhoenixDb) -> Vec<FolderLink> {
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT item_id, folder_id, position FROM item_folders ORDER BY item_id, folder_id",
            )
            .expect("prepare folder snapshot");
        stmt.query_map([], |row| {
            Ok(FolderLink {
                item_id: row.get(0)?,
                folder_id: row.get(1)?,
                position: row.get(2)?,
            })
        })
        .expect("query folder snapshot")
        .collect::<std::result::Result<Vec<_>, _>>()
        .expect("read folder snapshot")
    }

    fn snapshot(db: &PhoenixDb) -> (Vec<ItemRow>, Vec<TagLink>, Vec<FolderLink>) {
        (item_rows(db), tag_links(db), folder_links(db))
    }

    fn change_set_state(db: &PhoenixDb, id: i64) -> Option<String> {
        db.conn()
            .query_row("SELECT state FROM change_sets WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .expect("read change set state")
    }

    fn op_log_count(db: &PhoenixDb) -> i64 {
        db.conn()
            .query_row("SELECT COUNT(*) FROM op_log", [], |row| row.get(0))
            .expect("count op_log")
    }

    fn change_set_ids(db: &PhoenixDb) -> Vec<i64> {
        let mut stmt = db
            .conn()
            .prepare("SELECT id FROM change_sets ORDER BY id")
            .expect("prepare change set ids");
        stmt.query_map([], |row| row.get(0))
            .expect("query change set ids")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("read change set ids")
    }

    fn assert_invalid<T: std::fmt::Debug>(result: Result<T>) {
        assert!(
            matches!(result, Err(PhoenixError::InvalidInput(_))),
            "expected InvalidInput, got {result:?}"
        );
    }

    #[test]
    fn add_tag_apply_and_undo_restore_assignment_and_tags_text() {
        let mut db = seeded();
        let cs = change_set(
            1,
            10_000,
            vec![ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
                suggested: true,
                provenance: provenance("ai:tagger-v1", 900, Some(8_500)),
            }],
        );

        assert_eq!(db.apply_change_set(&cs, "device-a").unwrap(), 1);
        assert_eq!(
            tag_links(&db),
            vec![TagLink {
                item_id: 1,
                tag_id: 1,
                suggested: 1,
                source: "ai:tagger-v1".into(),
                updated_at_ms: 900,
                confidence_bps: Some(8_500),
            }]
        );
        assert_eq!(item_row(&db, 1).tags_text, "cat");

        assert_eq!(db.undo_change_set(ChangeSetId(1), "device-a").unwrap(), 1);
        assert!(tag_links(&db).is_empty());
        assert_eq!(item_row(&db, 1).tags_text, "");
        assert_eq!(change_set_state(&db, 1).as_deref(), Some("undone"));
    }

    #[test]
    fn add_tag_over_existing_assignment_undo_restores_provenance() {
        let mut db = seeded();
        seed_assignment(&db, 1, 1, true, "eagle-import", 50, Some(9_000));
        let cs = change_set(
            2,
            20_000,
            vec![ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("user", 100, None),
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(
            tag_links(&db),
            vec![TagLink {
                item_id: 1,
                tag_id: 1,
                suggested: 0,
                source: "user".into(),
                updated_at_ms: 100,
                confidence_bps: None,
            }]
        );

        db.undo_change_set(ChangeSetId(2), "device-a").unwrap();
        assert_eq!(
            tag_links(&db),
            vec![TagLink {
                item_id: 1,
                tag_id: 1,
                suggested: 1,
                source: "eagle-import".into(),
                updated_at_ms: 50,
                confidence_bps: Some(9_000),
            }]
        );
        assert_eq!(item_row(&db, 1).tags_text, "cat");
    }

    #[test]
    fn remove_tag_apply_and_undo_restore_assignment() {
        let mut db = seeded();
        seed_assignment(&db, 1, 2, true, "ai:test", 75, Some(4_000));
        db.conn()
            .execute("UPDATE items SET tags_text = 'dog' WHERE id = 1", [])
            .unwrap();
        let cs = change_set(
            3,
            30_000,
            vec![ChangeOp::RemoveTag {
                item_id: ItemId(1),
                tag_id: TagId(2),
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert!(tag_links(&db).is_empty());
        assert_eq!(item_row(&db, 1).tags_text, "");

        db.undo_change_set(ChangeSetId(3), "device-a").unwrap();
        assert_eq!(
            tag_links(&db),
            vec![TagLink {
                item_id: 1,
                tag_id: 2,
                suggested: 1,
                source: "ai:test".into(),
                updated_at_ms: 75,
                confidence_bps: Some(4_000),
            }]
        );
        assert_eq!(item_row(&db, 1).tags_text, "dog");
    }

    #[test]
    fn accept_suggested_tag_clears_flag_and_undo_restores_it() {
        let mut db = seeded();
        seed_assignment(&db, 1, 1, true, "ai:suggest-v1", 42, Some(7_300));
        let cs = change_set(
            4,
            40_000,
            vec![ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(
            tag_links(&db),
            vec![TagLink {
                item_id: 1,
                tag_id: 1,
                suggested: 0,
                source: "ai:suggest-v1".into(),
                updated_at_ms: 42,
                confidence_bps: Some(7_300),
            }]
        );

        db.undo_change_set(ChangeSetId(4), "device-a").unwrap();
        assert_eq!(tag_links(&db)[0].suggested, 1);
        assert_eq!(tag_links(&db)[0].source, "ai:suggest-v1");
    }

    #[test]
    fn add_to_folder_apply_and_undo_remove_membership() {
        let mut db = seeded();
        let cs = change_set(
            5,
            50_000,
            vec![ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(1),
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(
            folder_links(&db),
            vec![FolderLink {
                item_id: 1,
                folder_id: 1,
                position: 0,
            }]
        );

        db.undo_change_set(ChangeSetId(5), "device-a").unwrap();
        assert!(folder_links(&db).is_empty());
    }

    #[test]
    fn remove_from_folder_apply_and_undo_restore_membership() {
        let mut db = seeded();
        seed_folder_membership(&db, 1, 1, 0);
        let cs = change_set(
            6,
            60_000,
            vec![ChangeOp::RemoveFromFolder {
                item_id: ItemId(1),
                folder_id: FolderId(1),
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert!(folder_links(&db).is_empty());

        db.undo_change_set(ChangeSetId(6), "device-a").unwrap();
        assert_eq!(
            folder_links(&db),
            vec![FolderLink {
                item_id: 1,
                folder_id: 1,
                position: 0,
            }]
        );
    }

    fn apply_as(db: &mut PhoenixDb, id: u64, actor: &str, ops: Vec<ChangeOp>) -> ChangeSetId {
        let mut cs = change_set(id, 100, ops);
        cs.actor = actor.into();
        db.apply_change_set(&cs, "sample").unwrap();
        cs.id
    }

    fn set_rating(rating: u8) -> ChangeOp {
        ChangeOp::SetRating {
            item_id: ItemId(1),
            rating,
        }
    }

    fn set_favourite(favourite: bool) -> ChangeOp {
        ChangeOp::SetFavourite {
            item_id: ItemId(2),
            favourite,
        }
    }

    fn execute_sql(db: &PhoenixDb, statement: &str) {
        db.conn().execute_batch(statement).unwrap()
    }

    fn assert_undo_refused(db: &mut PhoenixDb, id: ChangeSetId) {
        let before = snapshot(db);
        let result = db.undo_change_set(id, "sample");
        assert_eq!(snapshot(db), before, "undo returned {result:?}");
        assert_eq!(
            change_set_state(db, id.0 as i64).as_deref(),
            Some("applied")
        );
        assert_invalid(result);
    }

    #[test]
    fn assistant_undo_checks_the_whole_receipt_before_writing_and_can_retry() {
        for actor in ["assistant", "mobile-assistant"] {
            let mut db = seeded();
            let id = apply_as(
                &mut db,
                33,
                actor,
                vec![set_rating(3), set_favourite(false)],
            );
            // Favourite would be undone first. A write here would mask the
            // rating conflict with a storage error, even if rolled back.
            execute_sql(
                &db,
                "UPDATE items SET rating=5, name='manual' WHERE id=1;
                 CREATE TEMP TRIGGER forbid_update BEFORE UPDATE OF favourite ON items
                 BEGIN SELECT RAISE(ABORT,'premature write'); END;",
            );
            assert_undo_refused(&mut db, id);
            execute_sql(
                &db,
                "DROP TRIGGER forbid_update; UPDATE items SET rating=3 WHERE id=1",
            );
            assert_eq!(db.undo_change_set(id, "sample").unwrap(), 2);
            assert_eq!(item_row(&db, 1).name, "manual");
            assert_eq!(item_row(&db, 1).rating, 2);
            assert_eq!(item_row(&db, 2).favourite, 1);
            assert_invalid(db.undo_change_set(id, "sample"));
        }
    }

    #[test]
    fn assistant_undo_keeps_earlier_receipts_applied_on_conflict() {
        let mut db = seeded();
        // IDs are opaque. Apply order is the only ordering the caller can use.
        let first = apply_as(&mut db, 90, "mobile-assistant", vec![set_rating(3)]);
        let second = apply_as(&mut db, 10, "mobile-assistant", vec![set_rating(5)]);
        let last = apply_as(&mut db, 60, "mobile-assistant", vec![set_favourite(false)]);
        execute_sql(&db, "UPDATE items SET rating=4 WHERE id=1");
        db.undo_change_set(last, "sample").unwrap();
        assert_undo_refused(&mut db, second);
        assert_eq!(change_set_state(&db, 60).as_deref(), Some("undone"));
        assert_eq!(change_set_state(&db, 90).as_deref(), Some("applied"));
        assert_eq!(item_row(&db, 2).favourite, 1);
        assert_eq!(item_row(&db, 1).rating, 4);
        execute_sql(&db, "UPDATE items SET rating=5 WHERE id=1");
        assert_undo_refused(&mut db, first);
        db.undo_change_set(second, "sample").unwrap();
        db.undo_change_set(first, "sample").unwrap();
        assert_eq!(item_row(&db, 1).rating, 2);
    }

    #[test]
    fn assistant_undo_checks_only_the_last_write_to_each_field() {
        let mut db = seeded();
        let before = snapshot(&db);
        let id = apply_as(
            &mut db,
            10,
            "assistant",
            vec![
                set_rating(3),
                set_favourite(false),
                set_rating(9),
                set_favourite(true),
            ],
        );
        assert_eq!(db.undo_change_set(id, "sample").unwrap(), 4);
        assert_eq!(before, snapshot(&db));
    }

    #[test]
    fn assistant_undo_unwinds_a_suggestion_accepted_in_the_same_receipt() {
        let mut db = seeded();
        let item_id = ItemId(1);
        let tag_id = TagId(1);
        let id = apply_as(
            &mut db,
            11,
            "assistant",
            vec![
                ChangeOp::AddTag {
                    item_id,
                    tag_id,
                    suggested: true,
                    provenance: provenance("assistant", 300, Some(9000)),
                },
                ChangeOp::AcceptSuggestedTag { item_id, tag_id },
            ],
        );
        assert_eq!(db.undo_change_set(id, "sample").unwrap(), 2);
        assert!(tag_links(&db).is_empty());
    }

    #[test]
    fn assistant_undo_rejects_missing_or_mismatched_operations() {
        for mutation in [
            "DELETE FROM op_log WHERE seq=(SELECT max(seq) FROM op_log)",
            "UPDATE op_log SET forward_json=(SELECT forward_json FROM op_log ORDER BY seq LIMIT 1)",
            "UPDATE op_log SET inverse_json=(SELECT inverse_json FROM op_log ORDER BY seq LIMIT 1)",
        ] {
            let mut db = seeded();
            let id = apply_as(
                &mut db,
                11,
                "mobile-assistant",
                vec![set_rating(3), set_favourite(false)],
            );
            execute_sql(&db, mutation);
            assert_undo_refused(&mut db, id);
        }
    }

    #[test]
    fn assistant_undo_preserves_reassigned_tags_and_changed_folder_membership() {
        for mutation in [
            "UPDATE item_tags SET confidence_bps=123",
            "UPDATE item_tags SET source='other'",
            "UPDATE item_tags SET suggested=1",
            "UPDATE item_tags SET updated_at_ms=302",
            "DELETE FROM item_folders WHERE item_id=1",
            "INSERT INTO item_folders (item_id, folder_id, position) VALUES (2,1,9)",
        ] {
            let mut db = seeded();
            seed_folder_membership(&db, 2, 1, 4);
            let id = apply_as(
                &mut db,
                11,
                "assistant",
                vec![
                    ChangeOp::AddTag {
                        item_id: ItemId(1),
                        tag_id: TagId(1),
                        suggested: false,
                        provenance: provenance("assistant", 300, None),
                    },
                    ChangeOp::AddToFolder {
                        item_id: ItemId(1),
                        folder_id: FolderId(1),
                    },
                    ChangeOp::RemoveFromFolder {
                        item_id: ItemId(2),
                        folder_id: FolderId(1),
                    },
                ],
            );
            execute_sql(&db, mutation);
            assert_undo_refused(&mut db, id);
        }
    }

    #[test]
    fn assistant_undo_rolls_back_an_inverse_failure() {
        let mut db = seeded();
        let id = apply_as(
            &mut db,
            11,
            "assistant",
            vec![set_rating(3), set_favourite(false)],
        );
        let before = snapshot(&db);
        execute_sql(
            &db,
            "CREATE TEMP TRIGGER fail_second BEFORE UPDATE OF rating ON items
             BEGIN SELECT RAISE(ABORT,'write failure'); END;",
        );
        assert!(matches!(
            db.undo_change_set(id, "sample"),
            Err(PhoenixError::Storage(_))
        ));
        assert_eq!(snapshot(&db), before);
        assert_eq!(change_set_state(&db, 11).as_deref(), Some("applied"));
    }

    #[test]
    fn non_assistant_undo_keeps_its_existing_behavior() {
        let mut db = seeded();
        let id = apply_as(&mut db, 20, "user", vec![set_rating(3)]);
        execute_sql(&db, "UPDATE items SET rating=1 WHERE id=1");
        db.undo_change_set(id, "sample").unwrap();
        assert_eq!(item_row(&db, 1).rating, 2);
    }

    #[test]
    fn set_rating_is_clamped_and_undo_restores_previous_rating() {
        let mut db = seeded();
        let cs = change_set(
            7,
            70_000,
            vec![ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 9,
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).rating, 5);

        let entry = db.list_op_log_since(0, 10).unwrap().remove(0);
        assert_eq!(
            entry.inverse,
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 2,
            }
        );

        db.undo_change_set(ChangeSetId(7), "device-a").unwrap();
        assert_eq!(item_row(&db, 1).rating, 2);
    }

    #[test]
    fn set_content_rating_roundtrips_every_variant_and_undo() {
        for (offset, rating) in [
            ContentRating::Unrated,
            ContentRating::Safe,
            ContentRating::Suggestive,
            ContentRating::Explicit,
        ]
        .into_iter()
        .enumerate()
        {
            let mut db = seeded();
            let id = 100 + offset as u64;
            let cs = change_set(
                id,
                80_000 + offset as i64,
                vec![ChangeOp::SetContentRating {
                    item_id: ItemId(1),
                    rating,
                }],
            );

            db.apply_change_set(&cs, "device-a").unwrap();
            assert_eq!(item_row(&db, 1).content_rating, rating.as_str());

            db.undo_change_set(ChangeSetId(id), "device-a").unwrap();
            assert_eq!(item_row(&db, 1).content_rating, "safe");
        }
    }

    #[test]
    fn set_favourite_apply_and_undo() {
        let mut db = seeded();
        let cs = change_set(
            8,
            90_000,
            vec![ChangeOp::SetFavourite {
                item_id: ItemId(1),
                favourite: true,
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).favourite, 1);

        db.undo_change_set(ChangeSetId(8), "device-a").unwrap();
        assert_eq!(item_row(&db, 1).favourite, 0);
    }

    #[test]
    fn set_seen_apply_and_undo() {
        let mut db = seeded();
        let cs = change_set(
            9,
            100_000,
            vec![ChangeOp::SetSeen {
                item_id: ItemId(1),
                seen: true,
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).seen, 1);

        db.undo_change_set(ChangeSetId(9), "device-a").unwrap();
        assert_eq!(item_row(&db, 1).seen, 0);
    }

    #[test]
    fn comment_upsert_and_delete_apply_and_undo() {
        use phoenix_core::comment::{CommentAnchor, ItemComment};
        let mut db = seeded();
        let comment = ItemComment {
            id: "C1".into(),
            item_id: ItemId(1),
            anchor: CommentAnchor::Time { seconds: 4.5 },
            text: "first".into(),
            created_at_ms: 1,
            modified_at_ms: 1,
            eagle_extra_json: None,
        };
        let list = |db: &PhoenixDb| crate::comments::list_comments(db.conn(), ItemId(1)).unwrap();

        db.apply_change_set(
            &change_set(
                40,
                1_000,
                vec![ChangeOp::UpsertComment {
                    comment: comment.clone(),
                }],
            ),
            "device-a",
        )
        .unwrap();
        assert_eq!(list(&db), vec![comment.clone()]);

        let edited = ItemComment {
            text: "second".into(),
            modified_at_ms: 2,
            ..comment.clone()
        };
        db.apply_change_set(
            &change_set(
                41,
                2_000,
                vec![ChangeOp::UpsertComment {
                    comment: edited.clone(),
                }],
            ),
            "device-a",
        )
        .unwrap();
        db.apply_change_set(
            &change_set(
                42,
                3_000,
                vec![ChangeOp::DeleteComment {
                    item_id: ItemId(1),
                    comment_id: "C1".into(),
                }],
            ),
            "device-a",
        )
        .unwrap();
        assert!(list(&db).is_empty());

        db.undo_change_set(ChangeSetId(42), "device-a").unwrap();
        assert_eq!(list(&db), vec![edited]);
        db.undo_change_set(ChangeSetId(41), "device-a").unwrap();
        assert_eq!(list(&db), vec![comment.clone()]);
        db.undo_change_set(ChangeSetId(40), "device-a").unwrap();
        assert!(list(&db).is_empty());

        // A change set cannot add an over-long comment.
        let long = ItemComment {
            id: "L1".into(),
            text: "x".repeat(phoenix_core::comment::MAX_COMMENT_CHARS + 500),
            ..comment
        };
        let refused = db.apply_change_set(
            &change_set(
                44,
                3_500,
                vec![ChangeOp::UpsertComment {
                    comment: long.clone(),
                }],
            ),
            "device-a",
        );
        assert!(
            refused.is_err_and(|e| e.to_string().contains("longer than")),
            "a forward write is length-checked"
        );
        assert!(list(&db).is_empty());

        // An Eagle comment that long can be deleted and the delete undone.
        crate::comments::replace_from_eagle(db.conn(), ItemId(1), std::slice::from_ref(&long))
            .unwrap();
        db.apply_change_set(
            &change_set(
                43,
                4_000,
                vec![ChangeOp::DeleteComment {
                    item_id: ItemId(1),
                    comment_id: "L1".into(),
                }],
            ),
            "device-a",
        )
        .unwrap();
        assert!(list(&db).is_empty());
        db.undo_change_set(ChangeSetId(43), "device-a").unwrap();
        assert_eq!(list(&db), vec![long]);
    }

    #[test]
    fn set_annotation_apply_and_undo_restore_none() {
        let mut db = seeded();
        let cs = change_set(
            10,
            110_000,
            vec![ChangeOp::SetAnnotation {
                item_id: ItemId(1),
                annotation: Some("afterglow".into()),
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).annotation.as_deref(), Some("afterglow"));

        db.undo_change_set(ChangeSetId(10), "device-a").unwrap();
        assert_eq!(item_row(&db, 1).annotation, None);
    }

    #[test]
    fn set_annotation_none_and_undo_restore_existing_text() {
        let mut db = seeded();
        let cs = change_set(
            11,
            120_000,
            vec![ChangeOp::SetAnnotation {
                item_id: ItemId(2),
                annotation: None,
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 2).annotation, None);

        db.undo_change_set(ChangeSetId(11), "device-a").unwrap();
        assert_eq!(item_row(&db, 2).annotation.as_deref(), Some("night sky"));
    }

    #[test]
    fn rename_item_apply_and_undo_restore_previous_name() {
        let mut db = seeded();
        let cs = change_set(
            12,
            130_000,
            vec![ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "dawn".into(),
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).name, "dawn");

        db.undo_change_set(ChangeSetId(12), "device-a").unwrap();
        assert_eq!(item_row(&db, 1).name, "sunset");
    }

    #[test]
    fn move_to_trash_apply_and_undo_restore_untrashed_state() {
        let mut db = seeded();
        let cs = change_set(
            13,
            140_000,
            vec![ChangeOp::MoveToTrash { item_id: ItemId(1) }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).trashed_at_ms, Some(140_000));

        db.undo_change_set(ChangeSetId(13), "device-a").unwrap();
        assert_eq!(item_row(&db, 1).trashed_at_ms, None);
    }

    #[test]
    fn move_to_trash_rejects_already_trashed_item_atomically() {
        let mut db = seeded();
        db.conn()
            .execute("UPDATE items SET trashed_at_ms = 500 WHERE id = 2", [])
            .unwrap();
        let before = snapshot(&db);
        let cs = change_set(
            14,
            150_000,
            vec![ChangeOp::MoveToTrash { item_id: ItemId(2) }],
        );

        assert_invalid(db.apply_change_set(&cs, "device-a"));
        assert_eq!(snapshot(&db), before);
        assert_eq!(op_log_count(&db), 0);
        assert!(change_set_ids(&db).is_empty());
    }

    #[test]
    fn restore_from_trash_apply_and_undo_retrash_item() {
        let mut db = seeded();
        db.conn()
            .execute("UPDATE items SET trashed_at_ms = 4_000 WHERE id = 2", [])
            .unwrap();
        let cs = change_set(
            15,
            160_000,
            vec![ChangeOp::RestoreFromTrash { item_id: ItemId(2) }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 2).trashed_at_ms, None);

        db.undo_change_set(ChangeSetId(15), "device-a").unwrap();
        assert_eq!(item_row(&db, 2).trashed_at_ms, Some(4_000));
    }

    #[test]
    fn restore_from_trash_rejects_untrashed_item() {
        let mut db = seeded();
        let cs = change_set(
            16,
            170_000,
            vec![ChangeOp::RestoreFromTrash { item_id: ItemId(1) }],
        );
        assert_invalid(db.apply_change_set(&cs, "device-a"));
        assert_eq!(op_log_count(&db), 0);
    }

    #[test]
    fn multi_op_apply_then_undo_restores_exact_db_state() {
        let mut db = seeded();
        let before = snapshot(&db);
        let ops = vec![
            ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(2),
                suggested: true,
                provenance: provenance("ai:test", 200, Some(6_000)),
            },
            ChangeOp::AddTag {
                item_id: ItemId(2),
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("user", 201, None),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(1),
            },
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 4,
            },
            ChangeOp::SetContentRating {
                item_id: ItemId(1),
                rating: ContentRating::Suggestive,
            },
            ChangeOp::SetFavourite {
                item_id: ItemId(1),
                favourite: true,
            },
            ChangeOp::SetSeen {
                item_id: ItemId(1),
                seen: true,
            },
            ChangeOp::SetAnnotation {
                item_id: ItemId(1),
                annotation: Some("dusk".into()),
            },
            ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "dusk".into(),
            },
        ];
        let cs = change_set(20, 200_000, ops.clone());

        assert_eq!(db.apply_change_set(&cs, "device-a").unwrap(), 9);
        assert_ne!(snapshot(&db), before);
        assert_eq!(op_log_count(&db), 9);

        let stored_ops: String = db
            .conn()
            .query_row(
                "SELECT ops_json FROM change_sets WHERE id = 20",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let receipt: AppliedOpsReceipt = serde_json::from_str(&stored_ops).unwrap();
        assert_eq!(receipt.v, 1);
        assert_eq!(receipt.count, ops.len());
        assert_eq!(
            read_change_set_ops(db.conn(), ChangeSetId(20)).unwrap(),
            ops
        );

        assert_eq!(db.undo_change_set(ChangeSetId(20), "device-a").unwrap(), 9);
        assert_eq!(snapshot(&db), before);
        assert_eq!(change_set_state(&db, 20).as_deref(), Some("undone"));
    }

    #[test]
    fn apply_rolls_back_entire_batch_when_a_target_is_missing() {
        let mut db = seeded();
        let before = snapshot(&db);
        let cs = change_set(
            21,
            210_000,
            vec![
                ChangeOp::SetRating {
                    item_id: ItemId(1),
                    rating: 5,
                },
                ChangeOp::AddTag {
                    item_id: ItemId(1),
                    tag_id: TagId(1),
                    suggested: false,
                    provenance: provenance("user", 1, None),
                },
                ChangeOp::RenameItem {
                    item_id: ItemId(1),
                    name: "broken".into(),
                },
                ChangeOp::SetFavourite {
                    item_id: ItemId(999),
                    favourite: true,
                },
            ],
        );

        let error = db.apply_change_set(&cs, "device-a").unwrap_err();
        assert!(matches!(error, PhoenixError::NotFound(_)), "got {error:?}");
        assert_eq!(snapshot(&db), before);
        assert_eq!(op_log_count(&db), 0);
        assert!(change_set_ids(&db).is_empty());
    }

    #[test]
    fn apply_rejects_missing_tag_and_folder_targets() {
        let mut db = seeded();
        let before = snapshot(&db);

        let missing_tag = change_set(
            22,
            220_000,
            vec![ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(99),
                suggested: false,
                provenance: provenance("user", 1, None),
            }],
        );
        assert!(matches!(
            db.apply_change_set(&missing_tag, "device-a"),
            Err(PhoenixError::NotFound(_))
        ));

        let missing_folder = change_set(
            23,
            230_000,
            vec![ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(99),
            }],
        );
        assert!(matches!(
            db.apply_change_set(&missing_folder, "device-a"),
            Err(PhoenixError::NotFound(_))
        ));

        assert_eq!(snapshot(&db), before);
        assert_eq!(op_log_count(&db), 0);
        assert!(change_set_ids(&db).is_empty());
    }

    #[test]
    fn undo_rejects_double_undo_and_non_applied_change_sets() {
        let mut db = seeded();
        let cs = change_set(
            24,
            240_000,
            vec![ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "dawn".into(),
            }],
        );
        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(db.undo_change_set(ChangeSetId(24), "device-a").unwrap(), 1);
        assert_invalid(db.undo_change_set(ChangeSetId(24), "device-a"));
        assert_eq!(change_set_state(&db, 24).as_deref(), Some("undone"));

        db.conn()
            .execute(
                "INSERT INTO change_sets (id, summary, actor, created_at_ms, state, ops_json)
                 VALUES (25, 'proposal', 'assistant', 1, 'proposed', '[]')",
                [],
            )
            .unwrap();
        assert_invalid(db.undo_change_set(ChangeSetId(25), "device-a"));
        assert_eq!(change_set_state(&db, 25).as_deref(), Some("proposed"));

        assert!(matches!(
            db.undo_change_set(ChangeSetId(404), "device-a"),
            Err(PhoenixError::NotFound(_))
        ));
    }

    #[test]
    fn undo_rolls_back_and_keeps_state_when_an_item_disappeared() {
        let mut db = seeded();
        let cs = change_set(
            26,
            260_000,
            vec![ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "dawn".into(),
            }],
        );
        db.apply_change_set(&cs, "device-a").unwrap();
        db.conn()
            .execute("DELETE FROM items WHERE id = 1", [])
            .unwrap();

        assert!(matches!(
            db.undo_change_set(ChangeSetId(26), "device-a"),
            Err(PhoenixError::NotFound(_))
        ));
        assert_eq!(change_set_state(&db, 26).as_deref(), Some("applied"));
        assert_eq!(op_log_count(&db), 1);
    }

    #[test]
    fn apply_rejects_reapplying_a_recorded_change_set() {
        let mut db = seeded();
        let cs = change_set(
            27,
            270_000,
            vec![ChangeOp::SetSeen {
                item_id: ItemId(1),
                seen: true,
            }],
        );
        db.apply_change_set(&cs, "device-a").unwrap();
        assert_invalid(db.apply_change_set(&cs, "device-a"));
        assert_eq!(op_log_count(&db), 1);
    }

    #[test]
    fn empty_device_id_is_rejected() {
        let mut db = seeded();
        let cs = change_set(
            28,
            280_000,
            vec![ChangeOp::SetSeen {
                item_id: ItemId(1),
                seen: true,
            }],
        );
        assert_invalid(db.apply_change_set(&cs, "   "));
        assert_eq!(op_log_count(&db), 0);

        assert_invalid(db.undo_change_set(ChangeSetId(28), ""));
    }

    #[test]
    fn list_op_log_since_returns_ordered_bounded_entries() {
        let mut db = seeded();
        db.apply_change_set(
            &change_set(
                30,
                1_000,
                vec![
                    ChangeOp::SetRating {
                        item_id: ItemId(1),
                        rating: 3,
                    },
                    ChangeOp::RenameItem {
                        item_id: ItemId(1),
                        name: "dawn".into(),
                    },
                ],
            ),
            "device-a",
        )
        .unwrap();
        db.apply_change_set(
            &change_set(
                31,
                2_000,
                vec![ChangeOp::SetFavourite {
                    item_id: ItemId(2),
                    favourite: false,
                }],
            ),
            "device-b",
        )
        .unwrap();

        let all = db.list_op_log_since(0, 10).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(
            all.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            all.iter()
                .map(|entry| entry.change_set_id)
                .collect::<Vec<_>>(),
            vec![ChangeSetId(30), ChangeSetId(30), ChangeSetId(31)]
        );
        assert_eq!(
            all.iter()
                .map(|entry| entry.device_id.as_str())
                .collect::<Vec<_>>(),
            vec!["device-a", "device-a", "device-b"]
        );
        assert_eq!(
            all.iter()
                .map(|entry| entry.timestamp_ms)
                .collect::<Vec<_>>(),
            vec![1_000, 1_000, 2_000]
        );
        assert_eq!(
            all[0].forward,
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 3,
            }
        );
        assert_eq!(
            all[0].inverse,
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 2,
            }
        );
        assert_eq!(
            all[1].inverse,
            ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "sunset".into(),
            }
        );

        assert_eq!(
            db.list_op_log_since(1, 10)
                .unwrap()
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(
            db.list_op_log_since(0, 2)
                .unwrap()
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(db.list_op_log_since(3, 10).unwrap().is_empty());
        assert!(db.list_op_log_since(0, 0).unwrap().is_empty());
    }

    #[test]
    fn prune_op_log_before_deletes_old_entries_and_orphan_change_sets() {
        let mut db = seeded();
        db.apply_change_set(
            &change_set(
                40,
                1_000,
                vec![
                    ChangeOp::SetRating {
                        item_id: ItemId(1),
                        rating: 4,
                    },
                    ChangeOp::SetSeen {
                        item_id: ItemId(1),
                        seen: true,
                    },
                ],
            ),
            "device-a",
        )
        .unwrap();
        db.apply_change_set(
            &change_set(
                41,
                9_000,
                vec![ChangeOp::SetFavourite {
                    item_id: ItemId(1),
                    favourite: true,
                }],
            ),
            "device-a",
        )
        .unwrap();
        db.apply_change_set(&change_set(42, 1_500, vec![]), "device-a")
            .unwrap();
        assert_eq!(change_set_ids(&db), vec![40, 41, 42]);

        assert_eq!(db.prune_op_log_before(5_000).unwrap(), 2);
        assert_eq!(op_log_count(&db), 1);
        assert_eq!(change_set_ids(&db), vec![41]);
        assert_eq!(
            db.list_op_log_since(0, 10).unwrap()[0].change_set_id,
            ChangeSetId(41)
        );

        assert_eq!(db.prune_op_log_before(9_000).unwrap(), 0);
        assert_eq!(change_set_ids(&db), vec![41]);
        assert_eq!(db.prune_op_log_before(9_001).unwrap(), 1);
        assert!(change_set_ids(&db).is_empty());
        assert_eq!(op_log_count(&db), 0);
    }
    #[test]
    fn undo_replays_repeated_writes_to_same_field_in_reverse_order() {
        let mut db = seeded();
        let cs = change_set(
            50,
            300_000,
            vec![
                ChangeOp::SetRating {
                    item_id: ItemId(1),
                    rating: 3,
                },
                ChangeOp::SetRating {
                    item_id: ItemId(1),
                    rating: 5,
                },
            ],
        );
        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).rating, 5);
        db.undo_change_set(ChangeSetId(50), "device-a").unwrap();
        assert_eq!(item_row(&db, 1).rating, 2);

        let cs = change_set(
            51,
            301_000,
            vec![
                ChangeOp::SetAnnotation {
                    item_id: ItemId(1),
                    annotation: Some("first".into()),
                },
                ChangeOp::SetAnnotation {
                    item_id: ItemId(1),
                    annotation: Some("second".into()),
                },
            ],
        );
        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).annotation.as_deref(), Some("second"));
        db.undo_change_set(ChangeSetId(51), "device-a").unwrap();
        assert_eq!(item_row(&db, 1).annotation, None);
    }

    #[test]
    fn undo_replays_trash_then_restore_in_reverse_order() {
        let mut db = seeded();
        let before = snapshot(&db);
        let cs = change_set(
            52,
            302_000,
            vec![
                ChangeOp::MoveToTrash { item_id: ItemId(1) },
                ChangeOp::RestoreFromTrash { item_id: ItemId(1) },
            ],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(item_row(&db, 1).trashed_at_ms, None);

        db.undo_change_set(ChangeSetId(52), "device-a").unwrap();
        assert_eq!(snapshot(&db), before);
    }

    #[test]
    fn undo_restores_original_folder_position() {
        let mut db = seeded();
        seed_folder_membership(&db, 1, 1, 0);
        seed_folder_membership(&db, 2, 1, 1);
        let before = folder_links(&db);
        let cs = change_set(
            53,
            303_000,
            vec![ChangeOp::RemoveFromFolder {
                item_id: ItemId(1),
                folder_id: FolderId(1),
            }],
        );

        db.apply_change_set(&cs, "device-a").unwrap();
        assert_eq!(
            folder_links(&db),
            vec![FolderLink {
                item_id: 2,
                folder_id: 1,
                position: 1,
            }]
        );

        let entry = db.list_op_log_since(0, 10).unwrap().pop().unwrap();
        assert_eq!(
            entry.inverse,
            ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(1),
            }
        );

        db.undo_change_set(ChangeSetId(53), "device-a").unwrap();
        assert_eq!(folder_links(&db), before);
    }

    fn seeded_bulk(item_count: u32, tag_count: u32, folder_count: u32) -> PhoenixDb {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let tx = db.conn_mut().transaction().expect("begin seed tx");
        {
            let mut ins_item = tx
                .prepare(
                    "INSERT INTO items
                         (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                          rating, content_rating, favourite, seen, annotation, tags_text)
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 1000, 1000, 0, 'unrated', 0, 0, NULL, '')",
                )
                .unwrap();
            for id in 1..=item_count {
                ins_item
                    .execute(params![id, format!("EAGLE{id:08}"), format!("item-{id}")])
                    .unwrap();
            }
            let mut ins_tag = tx
                .prepare("INSERT INTO tags (id, name, group_id) VALUES (?1, ?2, NULL)")
                .unwrap();
            for id in 1..=tag_count {
                ins_tag.execute(params![id, format!("tag-{id}")]).unwrap();
            }
            let mut ins_folder = tx
                .prepare(
                    "INSERT INTO folders (id, eagle_id, parent_id, name, modified_at_ms, sort_order)
                     VALUES (?1, ?2, NULL, ?3, 0, 0)",
                )
                .unwrap();
            for id in 1..=folder_count {
                ins_folder
                    .execute(params![id, format!("FLDR{id:08}"), format!("folder-{id}")])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        db
    }

    fn apply_sequential_reference(
        db: &mut PhoenixDb,
        base_id: u64,
        timestamp_ms: i64,
        ops: &[ChangeOp],
    ) -> Vec<ChangeSetId> {
        let mut ids = Vec::with_capacity(ops.len());
        for (idx, op) in ops.iter().enumerate() {
            let cs = change_set(base_id + idx as u64, timestamp_ms, vec![op.clone()]);
            db.apply_change_set(&cs, "device-a").unwrap();
            ids.push(cs.id);
        }
        ids
    }

    #[test]
    fn batched_apply_and_undo_match_sequential_execution_across_all_op_families() {
        let setup = || {
            let db = seeded_bulk(6, 4, 3);
            seed_assignment(&db, 1, 1, true, "ai:v1", 10, Some(8_000));
            seed_assignment(&db, 2, 2, false, "user", 20, None);
            seed_assignment(&db, 3, 3, true, "ai:v2", 30, Some(6_500));
            seed_folder_membership(&db, 1, 1, 0);
            seed_folder_membership(&db, 2, 1, 5);
            db.conn()
                .execute("UPDATE items SET trashed_at_ms = 4_200 WHERE id = 6", [])
                .unwrap();
            db.conn()
                .execute("UPDATE items SET tags_text = 'tag-1' WHERE id = 1", [])
                .unwrap();
            db.conn()
                .execute("UPDATE items SET tags_text = 'tag-2' WHERE id = 2", [])
                .unwrap();
            db.conn()
                .execute("UPDATE items SET tags_text = 'tag-3' WHERE id = 3", [])
                .unwrap();
            db
        };

        let ops = vec![
            ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(2),
                suggested: false,
                provenance: provenance("user", 100, None),
            },
            ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("user", 101, None),
            },
            ChangeOp::RemoveTag {
                item_id: ItemId(2),
                tag_id: TagId(2),
            },
            ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(3),
                tag_id: TagId(3),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(3),
                folder_id: FolderId(1),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(4),
                folder_id: FolderId(1),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(1),
            },
            ChangeOp::RemoveFromFolder {
                item_id: ItemId(2),
                folder_id: FolderId(1),
            },
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 9,
            },
            ChangeOp::SetContentRating {
                item_id: ItemId(2),
                rating: ContentRating::Suggestive,
            },
            ChangeOp::SetFavourite {
                item_id: ItemId(3),
                favourite: true,
            },
            ChangeOp::SetSeen {
                item_id: ItemId(4),
                seen: true,
            },
            ChangeOp::MoveToTrash { item_id: ItemId(5) },
            ChangeOp::RestoreFromTrash { item_id: ItemId(6) },
            ChangeOp::SetAnnotation {
                item_id: ItemId(1),
                annotation: Some("mixed note".into()),
            },
            ChangeOp::RenameItem {
                item_id: ItemId(2),
                name: "renamed-2".into(),
            },
        ];

        let mut batched = setup();
        let before = snapshot(&batched);
        let cs = change_set(100, 50_000, ops.clone());
        assert_eq!(
            batched.apply_change_set(&cs, "device-a").unwrap(),
            ops.len() as u32
        );

        let mut sequential = setup();
        let seq_ids = apply_sequential_reference(&mut sequential, 1_000, 50_000, &ops);

        assert_eq!(snapshot(&batched), snapshot(&sequential));
        let batched_log: Vec<(ChangeOp, ChangeOp)> = batched
            .list_op_log_since(0, 100)
            .unwrap()
            .into_iter()
            .map(|e| (e.forward, e.inverse))
            .collect();
        let sequential_log: Vec<(ChangeOp, ChangeOp)> = sequential
            .list_op_log_since(0, 100)
            .unwrap()
            .into_iter()
            .map(|e| (e.forward, e.inverse))
            .collect();
        assert_eq!(batched_log, sequential_log);

        assert_eq!(
            batched
                .undo_change_set(ChangeSetId(100), "device-a")
                .unwrap(),
            ops.len() as u32
        );
        for id in seq_ids.into_iter().rev() {
            sequential.undo_change_set(id, "device-a").unwrap();
        }
        assert_eq!(snapshot(&batched), before);
        assert_eq!(snapshot(&batched), snapshot(&sequential));
    }

    #[test]
    fn batched_apply_and_undo_preserve_repeated_target_keys_and_folder_positions() {
        let setup = || {
            let db = seeded_bulk(4, 2, 2);
            seed_folder_membership(&db, 1, 1, 2);
            seed_folder_membership(&db, 2, 1, 7);
            db
        };

        // Exercises duplicate (item_id, tag_id), duplicate (item_id, folder_id),
        // RemoveFromFolder before AddToFolder on the same folder (which changes MAX(position)),
        // repeated scalar writes, and MoveToTrash -> RestoreFromTrash -> MoveToTrash.
        let ops = vec![
            ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
                suggested: true,
                provenance: provenance("ai:v1", 10, Some(7_000)),
            },
            ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
            },
            ChangeOp::RemoveTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
            },
            ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("user", 20, None),
            },
            ChangeOp::RemoveFromFolder {
                item_id: ItemId(2),
                folder_id: FolderId(1),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(3),
                folder_id: FolderId(1),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(4),
                folder_id: FolderId(1),
            },
            ChangeOp::RemoveFromFolder {
                item_id: ItemId(3),
                folder_id: FolderId(1),
            },
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 3,
            },
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 5,
            },
            ChangeOp::MoveToTrash { item_id: ItemId(4) },
            ChangeOp::RestoreFromTrash { item_id: ItemId(4) },
            ChangeOp::MoveToTrash { item_id: ItemId(4) },
        ];

        let mut batched = setup();
        let before = snapshot(&batched);
        let cs = change_set(200, 60_000, ops.clone());
        batched.apply_change_set(&cs, "device-a").unwrap();

        let mut sequential = setup();
        let seq_ids = apply_sequential_reference(&mut sequential, 2_000, 60_000, &ops);

        // Item 3 must get position 3 (after item 2 at position 7 was removed, leaving max 2),
        // and item 4 must get position 4.
        assert_eq!(snapshot(&batched), snapshot(&sequential));

        batched
            .undo_change_set(ChangeSetId(200), "device-a")
            .unwrap();
        for id in seq_ids.into_iter().rev() {
            sequential.undo_change_set(id, "device-a").unwrap();
        }
        assert_eq!(snapshot(&batched), before);
        assert_eq!(snapshot(&batched), snapshot(&sequential));
    }

    #[test]
    fn batched_assistant_preflight_detects_conflicts_and_missing_targets() {
        let setup = || {
            let mut db = seeded_bulk(4, 3, 2);
            seed_assignment(&db, 2, 2, false, "user", 10, None);
            db.conn()
                .execute("UPDATE items SET tags_text = 'tag-2' WHERE id = 2", [])
                .unwrap();
            seed_folder_membership(&db, 2, 1, 3);
            let before = snapshot(&db);
            let id = apply_as(
                &mut db,
                300,
                "assistant",
                vec![
                    ChangeOp::AddTag {
                        item_id: ItemId(1),
                        tag_id: TagId(1),
                        suggested: false,
                        provenance: provenance("assistant", 100, Some(9_000)),
                    },
                    ChangeOp::RemoveTag {
                        item_id: ItemId(2),
                        tag_id: TagId(2),
                    },
                    ChangeOp::AddToFolder {
                        item_id: ItemId(1),
                        folder_id: FolderId(1),
                    },
                    ChangeOp::RemoveFromFolder {
                        item_id: ItemId(2),
                        folder_id: FolderId(1),
                    },
                    ChangeOp::SetRating {
                        item_id: ItemId(3),
                        rating: 4,
                    },
                    ChangeOp::SetFavourite {
                        item_id: ItemId(4),
                        favourite: true,
                    },
                ],
            );
            (db, before, id)
        };

        // Clean batched assistant undo restores exact pre-image.
        {
            let (mut db, before, id) = setup();
            assert_eq!(db.undo_change_set(id, "sample").unwrap(), 6);
            assert_eq!(snapshot(&db), before);
        }

        // Conflict on any field refuses the whole undo without partial writes.
        for mutation in [
            "UPDATE item_tags SET source='manual' WHERE item_id=1 AND tag_id=1",
            "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps) VALUES (2, 2, 0, 'user', 200, NULL)",
            "DELETE FROM item_folders WHERE item_id=1 AND folder_id=1",
            "INSERT INTO item_folders (item_id, folder_id, position) VALUES (2, 1, 9)",
            "UPDATE items SET rating=1 WHERE id=3",
            "UPDATE items SET favourite=0 WHERE id=4",
        ] {
            let (mut db, _, id) = setup();
            execute_sql(&db, mutation);
            assert_undo_refused(&mut db, id);
        }

        // Missing item, tag, or folder returns NotFound and leaves state intact.
        for deletion in [
            "DELETE FROM items WHERE id=4",
            "DELETE FROM tags WHERE id=2",
            "DELETE FROM folders WHERE id=1",
        ] {
            let (mut db, _, id) = setup();
            execute_sql(&db, deletion);
            let before_undo = snapshot(&db);
            assert!(matches!(
                db.undo_change_set(id, "sample"),
                Err(PhoenixError::NotFound(_))
            ));
            assert_eq!(snapshot(&db), before_undo);
            assert_eq!(change_set_state(&db, 300).as_deref(), Some("applied"));
        }
    }

    #[test]
    fn legacy_ops_json_undo_and_read_change_set_ops_work_seamlessly() {
        let mut db = seeded();
        let before = snapshot(&db);
        let ops = vec![
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 4,
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(2),
                folder_id: FolderId(1),
            },
        ];
        // Apply normally (writes compact receipt), then overwrite ops_json with legacy array.
        let id = apply_as(&mut db, 400, "assistant", ops.clone());
        let compact_json: String = db
            .conn()
            .query_row(
                "SELECT ops_json FROM change_sets WHERE id = 400",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(compact_json.starts_with('{'));
        assert_eq!(read_change_set_ops(db.conn(), id).unwrap(), ops);

        // Overwrite with legacy JSON array to simulate pre-upgrade DB row.
        let legacy_json = serde_json::to_string(&ops).unwrap();
        db.conn()
            .execute(
                "UPDATE change_sets SET ops_json = ?1 WHERE id = 400",
                [&legacy_json],
            )
            .unwrap();
        assert_eq!(read_change_set_ops(db.conn(), id).unwrap(), ops);

        // Conflict detection still works on legacy assistant rows.
        execute_sql(&db, "UPDATE items SET rating = 1 WHERE id = 1");
        assert_undo_refused(&mut db, id);
        execute_sql(&db, "UPDATE items SET rating = 4 WHERE id = 1");

        // Clean undo on legacy row succeeds and restores exact pre-image.
        assert_eq!(db.undo_change_set(id, "sample").unwrap(), 2);
        assert_eq!(snapshot(&db), before);

        // Proposed row with JSON array and unknown ID are also handled.
        db.conn()
            .execute(
                "INSERT INTO change_sets (id, summary, actor, created_at_ms, state, ops_json)
                 VALUES (401, 'proposed', 'assistant', 100, 'proposed', ?1)",
                [&legacy_json],
            )
            .unwrap();
        assert_eq!(
            read_change_set_ops(db.conn(), ChangeSetId(401)).unwrap(),
            ops
        );
        assert!(
            read_change_set_ops(db.conn(), ChangeSetId(9999))
                .unwrap()
                .is_empty()
        );

        // Compact receipt rejects truncated op_log during read_change_set_ops.
        let id2 = apply_as(&mut db, 402, "user", ops.clone());
        execute_sql(
            &db,
            "DELETE FROM op_log WHERE change_set_id = 402 AND seq = (SELECT MAX(seq) FROM op_log WHERE change_set_id = 402)",
        );
        assert_invalid(read_change_set_ops(db.conn(), id2));
    }

    #[test]
    fn bulk_batch_deduplicates_ops_json_and_roundtrips_cleanly() {
        let mut db = seeded_bulk(200, 4, 4);
        let before = snapshot(&db);
        let mut ops = Vec::with_capacity(400);
        for i in 1..=200u32 {
            ops.push(ChangeOp::AddTag {
                item_id: ItemId(i),
                tag_id: TagId((i % 4) + 1),
                suggested: false,
                provenance: provenance("auto-filing", 10_000, None),
            });
            ops.push(ChangeOp::AddToFolder {
                item_id: ItemId(i),
                folder_id: FolderId((i % 4) + 1),
            });
        }
        let mut cs = change_set(500, 10_000, ops.clone());
        cs.actor = "assistant".into();
        assert_eq!(db.apply_change_set(&cs, "device-a").unwrap(), 400);

        let stored_ops_json: String = db
            .conn()
            .query_row(
                "SELECT ops_json FROM change_sets WHERE id = 500",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let full_json_len = serde_json::to_string(&ops).unwrap().len();
        assert!(
            stored_ops_json.len() < 160 && stored_ops_json.len() * 100 < full_json_len,
            "expected compact ops_json receipt, got {} bytes vs {} bytes full array",
            stored_ops_json.len(),
            full_json_len
        );
        assert_eq!(
            read_change_set_ops(db.conn(), ChangeSetId(500)).unwrap(),
            ops
        );

        assert_eq!(
            db.undo_change_set(ChangeSetId(500), "device-a").unwrap(),
            400
        );
        assert_eq!(snapshot(&db), before);
    }

    #[test]
    #[ignore = "40k-op performance and storage benchmark; run with --release -- --ignored --nocapture"]
    fn bench_40k_bulk_apply_and_assistant_undo() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bench.sqlite");
        let mut db = PhoenixDb::open(&db_path).unwrap();

        let item_count = 20_000u32;
        let tag_count = 10u32;
        let folder_count = 10u32;
        {
            let tx = db.conn_mut().transaction().unwrap();
            {
                let mut ins_item = tx
                    .prepare(
                        "INSERT INTO items
                             (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                              rating, content_rating, favourite, seen, annotation, tags_text)
                         VALUES (?1, ?2, ?3, 'jpg', 'image', 1000, 1000, 0, 'unrated', 0, 0, NULL, '')",
                    )
                    .unwrap();
                for id in 1..=item_count {
                    ins_item
                        .execute(params![id, format!("EAGLE{id:08}"), format!("item-{id}")])
                        .unwrap();
                }
                let mut ins_tag = tx
                    .prepare("INSERT INTO tags (id, name, group_id) VALUES (?1, ?2, NULL)")
                    .unwrap();
                for id in 1..=tag_count {
                    ins_tag.execute(params![id, format!("tag-{id}")]).unwrap();
                }
                let mut ins_folder = tx
                    .prepare(
                        "INSERT INTO folders (id, eagle_id, parent_id, name, modified_at_ms, sort_order)
                         VALUES (?1, ?2, NULL, ?3, 0, 0)",
                    )
                    .unwrap();
                for id in 1..=folder_count {
                    ins_folder
                        .execute(params![id, format!("FLDR{id:08}"), format!("folder-{id}")])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        db.conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let size_before = std::fs::metadata(&db_path).unwrap().len();

        let mut ops = Vec::with_capacity(40_000);
        for i in 1..=item_count {
            ops.push(ChangeOp::AddTag {
                item_id: ItemId(i),
                tag_id: TagId((i % tag_count) + 1),
                suggested: false,
                provenance: provenance("auto-filing", 10_000, None),
            });
            ops.push(ChangeOp::AddToFolder {
                item_id: ItemId(i),
                folder_id: FolderId((i % folder_count) + 1),
            });
        }
        let full_ops_json_bytes = serde_json::to_string(&ops).unwrap().len();
        let mut cs = change_set(9_001, 10_000, ops);
        cs.actor = "assistant".into();

        let t0 = std::time::Instant::now();
        assert_eq!(db.apply_change_set(&cs, "bench-device").unwrap(), 40_000);
        let apply_ms = t0.elapsed().as_secs_f64() * 1000.0;

        db.conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let size_after_apply = std::fs::metadata(&db_path).unwrap().len();
        let growth_bytes = size_after_apply.saturating_sub(size_before);

        let t1 = std::time::Instant::now();
        assert_eq!(
            db.undo_change_set(ChangeSetId(9_001), "bench-device")
                .unwrap(),
            40_000
        );
        let undo_ms = t1.elapsed().as_secs_f64() * 1000.0;

        eprintln!(
            "40k benchmark: apply={apply_ms:.1}ms, assistant_undo={undo_ms:.1}ms, \
             db_growth={:.2} MiB, avoided_ops_json_dup={:.2} MiB",
            growth_bytes as f64 / (1024.0 * 1024.0),
            full_ops_json_bytes as f64 / (1024.0 * 1024.0),
        );
    }
}
