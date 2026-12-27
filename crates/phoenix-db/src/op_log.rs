//! ChangeSet execution, 90-day rolling `op_log` + orphan `change_sets` pruning, and atomic undo
//! (D3, D12, D16, D17).

use std::collections::{BTreeSet, HashMap, HashSet};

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
        let ops_json = serde_json::to_string(&change_set.ops)
            .map_err(|e| PhoenixError::Storage(format!("serialize change set ops: {e}")))?;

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

        if can_batch_ops(&change_set.ops) {
            apply_ops_batch(
                &tx,
                change_set_id,
                change_set.created_at_ms,
                device_id,
                &change_set.ops,
            )?;
        } else {
            let mut insert_log = tx
                .prepare_cached(
                    "INSERT INTO op_log (change_set_id, timestamp_ms, device_id, forward_json, inverse_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| PhoenixError::Storage(format!("prepare op_log insert: {e}")))?;
            for op in &change_set.ops {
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
                let forward_json = serde_json::to_string(op)
                    .map_err(|e| PhoenixError::Storage(format!("serialize forward op: {e}")))?;
                let inverse_json = serde_json::to_string(&stored_inverse)
                    .map_err(|e| PhoenixError::Storage(format!("serialize inverse op: {e}")))?;
                insert_log
                    .execute(params![
                        change_set_id,
                        change_set.created_at_ms,
                        device_id,
                        forward_json,
                        inverse_json,
                    ])
                    .map_err(|e| PhoenixError::Storage(format!("append op_log entry: {e}")))?;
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
            .map(serde_json::from_str::<Vec<ChangeOp>>)
            .transpose()
            .map_err(|e| PhoenixError::Storage(format!("decode assistant receipt: {e}")))?;
        let entries = read_inverse_entries(&tx, change_set_id, expected.as_deref())?;
        if can_batch_undo(&entries) {
            undo_ops_batch(&tx, expected, &entries)?;
        } else {
            if let Some(ops) = expected {
                preflight_assistant(&tx, ops, &entries)?;
            }
            for entry in &entries {
                apply_op(
                    &tx,
                    &entry.inverse.op,
                    Some(&entry.inverse.restore),
                    entry.timestamp_ms,
                    Direction::Undo,
                )?;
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
            .prepare_cached(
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
            .prepare_cached("DELETE FROM op_log WHERE timestamp_ms < ?1")
            .and_then(|mut s| s.execute([cutoff_ms]))
            .map_err(|e| PhoenixError::Storage(format!("prune op_log: {e}")))?;
        tx.prepare_cached(
            "DELETE FROM change_sets
             WHERE NOT EXISTS (SELECT 1 FROM op_log WHERE op_log.change_set_id = change_sets.id)",
        )
        .and_then(|mut s| s.execute([]))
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
fn read_inverse_entries(
    tx: &Transaction<'_>,
    change_set_id: i64,
    expected: Option<&[ChangeOp]>,
) -> Result<Vec<StoredEntry>> {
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
    let mut entries = Vec::with_capacity(expected.map_or(0, <[ChangeOp]>::len));
    let mut forwards = expected.map(|ops| ops.iter().rev());
    while let Some(row) = rows.next().map_err(read_error)? {
        if let Some(ops) = &mut forwards {
            let raw: String = row.get(2).map_err(read_error)?;
            let forward: ChangeOp = serde_json::from_str(&raw)
                .map_err(|e| PhoenixError::Storage(format!("decode forward op: {e}")))?;
            if ops.next() != Some(&forward) {
                return Err(invalid_history());
            }
        }
        let raw: String = row.get(1).map_err(read_error)?;
        entries.push(StoredEntry {
            timestamp_ms: row.get(0).map_err(read_error)?,
            inverse: decode_stored_inverse(&raw)?,
        });
    }
    Ok(entries)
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

// Descending log sequence aligns each inverse with its forward operation.
// The last write to a field must match SQLite. Earlier writes must match
// the preimage of the next write, including when a field occurs twice.
fn preflight_assistant(
    tx: &Transaction<'_>,
    ops: Vec<ChangeOp>,
    entries: &[StoredEntry],
) -> Result<()> {
    preflight_assistant_with(ops, entries, |written| check_assistant_write(tx, written))
}

fn preflight_assistant_with(
    ops: Vec<ChangeOp>,
    entries: &[StoredEntry],
    mut check_write: impl FnMut(&ChangeOp) -> Result<()>,
) -> Result<()> {
    if ops.len() != entries.len() {
        return Err(invalid_history());
    }
    let mut restored = HashMap::new();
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
        check_write(&written)?;
    }
    Ok(())
}

fn check_assistant_write(tx: &Transaction<'_>, op: &ChangeOp) -> Result<()> {
    ensure_item(tx, op.item_id())?;
    let unchanged = match op {
        ChangeOp::SetRating { item_id, rating } => item_rating(tx, *item_id)? == *rating,
        ChangeOp::SetFavourite { item_id, favourite } => {
            item_favourite(tx, *item_id)? == *favourite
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
        return Err(PhoenixError::InvalidInput(
            "An item changed after this assistant edit. The newer edit was kept.".into(),
        ));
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
            let previous = item_favourite(tx, *item_id)?;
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
            let previous = item_seen(tx, *item_id)?;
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

#[derive(Clone)]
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

fn is_comment_op(op: &ChangeOp) -> bool {
    matches!(
        op,
        ChangeOp::UpsertComment { .. } | ChangeOp::DeleteComment { .. }
    )
}

fn can_batch_ops(ops: &[ChangeOp]) -> bool {
    ops.len() > 1 && !ops.iter().all(is_comment_op)
}

fn can_batch_undo(entries: &[StoredEntry]) -> bool {
    entries.len() > 1 && !entries.iter().all(|entry| is_comment_op(&entry.inverse.op))
}

const DIRTY_RATING: u8 = 1 << 0;
const DIRTY_CONTENT_RATING: u8 = 1 << 1;
const DIRTY_FAVOURITE: u8 = 1 << 2;
const DIRTY_SEEN: u8 = 1 << 3;
const DIRTY_ANNOTATION: u8 = 1 << 4;
const DIRTY_NAME: u8 = 1 << 5;
const DIRTY_TRASHED_AT: u8 = 1 << 6;

struct ItemState {
    rating_raw: i64,
    content_rating_raw: String,
    favourite: bool,
    seen: bool,
    annotation: Option<String>,
    name: String,
    trashed_at_ms: Option<i64>,
    dirty: u8,
}

impl ItemState {
    fn rating(&self, item_id: ItemId) -> Result<u8> {
        u8::try_from(self.rating_raw).map_err(|_| {
            PhoenixError::Storage(format!(
                "item {} has invalid rating {}",
                item_id.0, self.rating_raw
            ))
        })
    }

    fn content_rating(&self) -> Result<ContentRating> {
        ContentRating::from_canonical_str(&self.content_rating_raw).ok_or_else(|| {
            PhoenixError::Storage(format!(
                "unknown content_rating `{}`",
                self.content_rating_raw.to_ascii_lowercase()
            ))
        })
    }
}

struct TagState {
    assignment: Option<PreviousTagAssignment>,
    dirty: bool,
}

struct FolderState {
    position: Option<i64>,
    dirty: bool,
}

struct BatchState {
    items: HashMap<u32, ItemState>,
    tags: HashSet<u32>,
    folders: HashSet<u32>,
    item_tags: HashMap<(u32, u32), TagState>,
    item_folders: HashMap<(u32, u32), FolderState>,
    folder_max_pos: HashMap<u32, Option<i64>>,
    // Track touched memberships separately in folders with interleaved adds/removes.
    // The maximum untouched position stays fixed. The maximum touched position can fall.
    mixed_positions: HashMap<u32, BTreeSet<(i64, u32)>>,
}

impl BatchState {
    fn load<'a>(tx: &Transaction<'_>, ops: impl Iterator<Item = &'a ChangeOp>) -> Result<Self> {
        let mut item_ids: HashSet<u32> = HashSet::new();
        let mut tag_ids: HashSet<u32> = HashSet::new();
        let mut folder_ids: HashSet<u32> = HashSet::new();
        let mut tag_pairs: HashSet<(u32, u32)> = HashSet::new();
        let mut folder_pairs: HashSet<(u32, u32)> = HashSet::new();
        let mut add_folder_ids: HashSet<u32> = HashSet::new();
        let mut remove_folder_ids: HashSet<u32> = HashSet::new();

        let mut need_annotations = false;
        let mut need_names = false;
        for op in ops {
            need_annotations |= matches!(op, ChangeOp::SetAnnotation { .. });
            need_names |= matches!(op, ChangeOp::RenameItem { .. });
            if is_comment_op(op) {
                continue;
            }
            item_ids.insert(op.item_id().0);
            match op {
                ChangeOp::AddTag {
                    item_id, tag_id, ..
                }
                | ChangeOp::RemoveTag { item_id, tag_id }
                | ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
                    tag_ids.insert(tag_id.0);
                    tag_pairs.insert((item_id.0, tag_id.0));
                }
                ChangeOp::AddToFolder { item_id, folder_id } => {
                    folder_ids.insert(folder_id.0);
                    folder_pairs.insert((item_id.0, folder_id.0));
                    add_folder_ids.insert(folder_id.0);
                }
                ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                    folder_ids.insert(folder_id.0);
                    folder_pairs.insert((item_id.0, folder_id.0));
                    remove_folder_ids.insert(folder_id.0);
                }
                _ => {}
            }
        }

        let mut items = HashMap::with_capacity(item_ids.len());
        if !item_ids.is_empty() {
            let ids: Vec<u32> = item_ids.into_iter().collect();
            let ids_json = serde_json::to_string(&ids)
                .map_err(|e| PhoenixError::Storage(format!("encode batch item ids: {e}")))?;
            let mut stmt = tx
                .prepare_cached(
                    "SELECT id, rating, content_rating, favourite, seen,
                            CASE WHEN ?2 THEN annotation END,
                            CASE WHEN ?3 THEN name ELSE '' END, trashed_at_ms
                     FROM items WHERE id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(|e| PhoenixError::Storage(format!("prepare batch item lookup: {e}")))?;
            let rows = stmt
                .query_map(params![&ids_json, need_annotations, need_names], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        ItemState {
                            rating_raw: row.get(1)?,
                            content_rating_raw: row.get(2)?,
                            favourite: row.get::<_, i64>(3)? != 0,
                            seen: row.get::<_, i64>(4)? != 0,
                            annotation: row.get(5)?,
                            name: row.get(6)?,
                            trashed_at_ms: row.get(7)?,
                            dirty: 0,
                        },
                    ))
                })
                .map_err(|e| PhoenixError::Storage(format!("read batch item lookup: {e}")))?;
            for row in rows {
                let (id, state) =
                    row.map_err(|e| PhoenixError::Storage(format!("read batch item row: {e}")))?;
                items.insert(id, state);
            }
        }

        let mut tags = HashSet::with_capacity(tag_ids.len());
        if !tag_ids.is_empty() {
            let ids: Vec<u32> = tag_ids.into_iter().collect();
            let ids_json = serde_json::to_string(&ids)
                .map_err(|e| PhoenixError::Storage(format!("encode batch tag ids: {e}")))?;
            let mut stmt = tx
                .prepare_cached("SELECT id FROM tags WHERE id IN (SELECT value FROM json_each(?1))")
                .map_err(|e| PhoenixError::Storage(format!("prepare batch tag lookup: {e}")))?;
            let rows = stmt
                .query_map([&ids_json], |row| row.get::<_, u32>(0))
                .map_err(|e| PhoenixError::Storage(format!("read batch tag lookup: {e}")))?;
            for row in rows {
                tags.insert(
                    row.map_err(|e| PhoenixError::Storage(format!("read batch tag row: {e}")))?,
                );
            }
        }

        let mut item_tags = HashMap::with_capacity(tag_pairs.len());
        if !tag_pairs.is_empty() {
            let pairs: Vec<[u32; 2]> = tag_pairs.into_iter().map(|(i, t)| [i, t]).collect();
            let pairs_json = serde_json::to_string(&pairs)
                .map_err(|e| PhoenixError::Storage(format!("encode batch tag pairs: {e}")))?;
            let mut stmt = tx
                .prepare_cached(
                    "SELECT item_id, tag_id, suggested, source, updated_at_ms, confidence_bps
                     FROM item_tags
                     WHERE (item_id, tag_id) IN (
                         SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                         FROM json_each(?1)
                     )",
                )
                .map_err(|e| {
                    PhoenixError::Storage(format!("prepare batch item_tags lookup: {e}"))
                })?;
            let rows = stmt
                .query_map([&pairs_json], |row| {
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
                .map_err(|e| PhoenixError::Storage(format!("read batch item_tags lookup: {e}")))?;
            for row in rows {
                let (key, assignment) = row
                    .map_err(|e| PhoenixError::Storage(format!("read batch item_tags row: {e}")))?;
                item_tags.insert(
                    key,
                    TagState {
                        assignment: Some(assignment),
                        dirty: false,
                    },
                );
            }
        }

        let mut folders = HashSet::with_capacity(folder_ids.len());
        if !folder_ids.is_empty() {
            let ids: Vec<u32> = folder_ids.into_iter().collect();
            let ids_json = serde_json::to_string(&ids)
                .map_err(|e| PhoenixError::Storage(format!("encode batch folder ids: {e}")))?;
            let mut stmt = tx
                .prepare_cached(
                    "SELECT id FROM folders WHERE id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(|e| PhoenixError::Storage(format!("prepare batch folder lookup: {e}")))?;
            let rows = stmt
                .query_map([&ids_json], |row| row.get::<_, u32>(0))
                .map_err(|e| PhoenixError::Storage(format!("read batch folder lookup: {e}")))?;
            for row in rows {
                folders.insert(
                    row.map_err(|e| PhoenixError::Storage(format!("read batch folder row: {e}")))?,
                );
            }
        }

        let mut item_folders = HashMap::with_capacity(folder_pairs.len());
        if !folder_pairs.is_empty() {
            let pairs: Vec<[u32; 2]> = folder_pairs.iter().map(|&(i, f)| [i, f]).collect();
            let pairs_json = serde_json::to_string(&pairs)
                .map_err(|e| PhoenixError::Storage(format!("encode batch folder pairs: {e}")))?;
            let mut stmt = tx
                .prepare_cached(
                    "SELECT item_id, folder_id, position
                     FROM item_folders
                     WHERE (item_id, folder_id) IN (
                         SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                         FROM json_each(?1)
                     )",
                )
                .map_err(|e| {
                    PhoenixError::Storage(format!("prepare batch item_folders lookup: {e}"))
                })?;
            let rows = stmt
                .query_map([&pairs_json], |row| {
                    Ok((
                        (row.get::<_, u32>(0)?, row.get::<_, u32>(1)?),
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| {
                    PhoenixError::Storage(format!("read batch item_folders lookup: {e}"))
                })?;
            for row in rows {
                let (key, position) = row.map_err(|e| {
                    PhoenixError::Storage(format!("read batch item_folders row: {e}"))
                })?;
                item_folders.insert(
                    key,
                    FolderState {
                        position: Some(position),
                        dirty: false,
                    },
                );
            }
        }

        let mut folder_max_pos = HashMap::new();
        let mut mixed_positions = HashMap::new();

        if !add_folder_ids.is_empty() {
            let mut simple_add_folders = Vec::new();
            let mut mixed_add_folders = Vec::new();
            for folder_id in add_folder_ids {
                if remove_folder_ids.contains(&folder_id) {
                    mixed_add_folders.push(folder_id);
                    mixed_positions.insert(folder_id, BTreeSet::new());
                } else {
                    simple_add_folders.push(folder_id);
                }
            }

            if !simple_add_folders.is_empty() {
                let ids_json = serde_json::to_string(&simple_add_folders)
                    .map_err(|e| PhoenixError::Storage(format!("encode folder max ids: {e}")))?;
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT folder_id, MAX(position)
                         FROM item_folders
                         WHERE folder_id IN (SELECT value FROM json_each(?1))
                         GROUP BY folder_id",
                    )
                    .map_err(|e| {
                        PhoenixError::Storage(format!("prepare folder max position lookup: {e}"))
                    })?;
                let rows = stmt
                    .query_map([&ids_json], |row| {
                        Ok((row.get::<_, u32>(0)?, row.get::<_, Option<i64>>(1)?))
                    })
                    .map_err(|e| {
                        PhoenixError::Storage(format!("read folder max position lookup: {e}"))
                    })?;
                for row in rows {
                    let (folder_id, max_pos) = row.map_err(|e| {
                        PhoenixError::Storage(format!("read folder max position row: {e}"))
                    })?;
                    folder_max_pos.insert(folder_id, max_pos);
                }
            }

            if !mixed_add_folders.is_empty() {
                let ids_json = serde_json::to_string(&mixed_add_folders).map_err(|e| {
                    PhoenixError::Storage(format!("encode mixed folder max ids: {e}"))
                })?;
                // Avoid a tuple NOT IN scan for every untouched member.
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT folder_id, item_id, position FROM item_folders
                     WHERE folder_id IN (SELECT value FROM json_each(?1))",
                    )
                    .map_err(|e| {
                        PhoenixError::Storage(format!("prepare mixed folder positions: {e}"))
                    })?;
                let rows = stmt
                    .query_map([&ids_json], |row| {
                        Ok((
                            row.get::<_, u32>(0)?,
                            row.get::<_, u32>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    })
                    .map_err(|e| {
                        PhoenixError::Storage(format!("read mixed folder positions: {e}"))
                    })?;
                for row in rows {
                    let (folder, item, pos) = row.map_err(|e| {
                        PhoenixError::Storage(format!("read mixed folder member: {e}"))
                    })?;
                    if folder_pairs.contains(&(item, folder)) {
                        mixed_positions
                            .get_mut(&folder)
                            .expect("mixed folder")
                            .insert((pos, item));
                    } else {
                        let max = folder_max_pos.entry(folder).or_default();
                        *max = (*max).max(Some(pos));
                    }
                }
            }
        }

        Ok(Self {
            items,
            tags,
            folders,
            item_tags,
            item_folders,
            folder_max_pos,
            mixed_positions,
        })
    }

    fn ensure_item(&self, item_id: ItemId) -> Result<&ItemState> {
        self.items
            .get(&item_id.0)
            .ok_or_else(|| PhoenixError::NotFound(format!("item {}", item_id.0)))
    }

    fn ensure_item_mut(&mut self, item_id: ItemId) -> Result<&mut ItemState> {
        self.items
            .get_mut(&item_id.0)
            .ok_or_else(|| PhoenixError::NotFound(format!("item {}", item_id.0)))
    }

    fn ensure_tag(&self, tag_id: TagId) -> Result<()> {
        if self.tags.contains(&tag_id.0) {
            Ok(())
        } else {
            Err(PhoenixError::NotFound(format!("tag {}", tag_id.0)))
        }
    }

    fn ensure_folder(&self, folder_id: FolderId) -> Result<()> {
        if self.folders.contains(&folder_id.0) {
            Ok(())
        } else {
            Err(PhoenixError::NotFound(format!("folder {}", folder_id.0)))
        }
    }

    fn next_folder_position(&self, folder_id: FolderId) -> Result<i64> {
        let fixed = self.folder_max_pos.get(&folder_id.0).copied().flatten();
        let touched = self
            .mixed_positions
            .get(&folder_id.0)
            .and_then(|positions| positions.last())
            .map(|&(pos, _)| pos);
        fixed.max(touched).map_or(Ok(0), |pos| {
            pos.checked_add(1)
                .ok_or_else(|| PhoenixError::Storage("folder position overflow".into()))
        })
    }

    fn check_assistant_write(&self, op: &ChangeOp) -> Result<()> {
        let item = self.ensure_item(op.item_id())?;
        let unchanged = match op {
            ChangeOp::SetRating { item_id, rating } => item.rating(*item_id)? == *rating,
            ChangeOp::SetFavourite { favourite, .. } => item.favourite == *favourite,
            ChangeOp::AddTag {
                item_id,
                tag_id,
                suggested,
                provenance,
            } => self
                .item_tags
                .get(&(item_id.0, tag_id.0))
                .and_then(|s| s.assignment.as_ref())
                .is_some_and(|t| t.suggested == *suggested && t.provenance == *provenance),
            ChangeOp::RemoveTag { item_id, tag_id } => {
                self.ensure_tag(*tag_id)?;
                self.item_tags
                    .get(&(item_id.0, tag_id.0))
                    .and_then(|s| s.assignment.as_ref())
                    .is_none()
            }
            ChangeOp::AddToFolder { item_id, folder_id } => self
                .item_folders
                .get(&(item_id.0, folder_id.0))
                .and_then(|s| s.position)
                .is_some(),
            ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                self.ensure_folder(*folder_id)?;
                self.item_folders
                    .get(&(item_id.0, folder_id.0))
                    .and_then(|s| s.position)
                    .is_none()
            }
            _ => return Err(invalid_history()),
        };
        if !unchanged {
            return Err(PhoenixError::InvalidInput(
                "An item changed after this assistant edit. The newer edit was kept.".into(),
            ));
        }
        Ok(())
    }

    fn replay_op(
        &mut self,
        tx: &Transaction<'_>,
        op: &ChangeOp,
        restore: Option<&RestoreMeta>,
        timestamp_ms: i64,
        direction: Direction,
    ) -> Result<StoredInverse> {
        match op {
            ChangeOp::AddTag {
                item_id,
                tag_id,
                suggested,
                provenance,
            } => {
                self.ensure_item(*item_id)?;
                self.ensure_tag(*tag_id)?;
                let previous = self
                    .item_tags
                    .get(&(item_id.0, tag_id.0))
                    .and_then(|s| s.assignment.clone());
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
                self.item_tags.insert(
                    (item_id.0, tag_id.0),
                    TagState {
                        assignment: Some(PreviousTagAssignment {
                            suggested: *suggested,
                            provenance: provenance.clone(),
                        }),
                        dirty: true,
                    },
                );
                Ok(StoredInverse::plain(inverse))
            }
            ChangeOp::RemoveTag { item_id, tag_id } => {
                self.ensure_item(*item_id)?;
                self.ensure_tag(*tag_id)?;
                let previous = self
                    .item_tags
                    .get(&(item_id.0, tag_id.0))
                    .and_then(|s| s.assignment.clone());
                let inverse = match previous {
                    Some(previous) => {
                        self.item_tags.insert(
                            (item_id.0, tag_id.0),
                            TagState {
                                assignment: None,
                                dirty: true,
                            },
                        );
                        ChangeOp::AddTag {
                            item_id: *item_id,
                            tag_id: *tag_id,
                            suggested: previous.suggested,
                            provenance: previous.provenance,
                        }
                    }
                    None => ChangeOp::RemoveTag {
                        item_id: *item_id,
                        tag_id: *tag_id,
                    },
                };
                Ok(StoredInverse::plain(inverse))
            }
            ChangeOp::AcceptSuggestedTag { item_id, tag_id } => {
                self.ensure_item(*item_id)?;
                self.ensure_tag(*tag_id)?;
                let entry = self
                    .item_tags
                    .get_mut(&(item_id.0, tag_id.0))
                    .and_then(|s| s.assignment.as_mut().map(|a| (a, &mut s.dirty)));
                let Some((assignment, dirty)) = entry else {
                    return Err(PhoenixError::NotFound(format!(
                        "tag {} is not assigned to item {}",
                        tag_id.0, item_id.0
                    )));
                };
                let inverse = ChangeOp::AddTag {
                    item_id: *item_id,
                    tag_id: *tag_id,
                    suggested: assignment.suggested,
                    provenance: assignment.provenance.clone(),
                };
                assignment.suggested = false;
                *dirty = true;
                Ok(StoredInverse::plain(inverse))
            }
            ChangeOp::AddToFolder { item_id, folder_id } => {
                self.ensure_item(*item_id)?;
                self.ensure_folder(*folder_id)?;
                let already_present = self
                    .item_folders
                    .get(&(item_id.0, folder_id.0))
                    .and_then(|s| s.position)
                    .is_some();
                let inverse = if already_present {
                    ChangeOp::AddToFolder {
                        item_id: *item_id,
                        folder_id: *folder_id,
                    }
                } else {
                    let position = match restore.and_then(|meta| meta.folder_position) {
                        Some(position) => position,
                        None => self.next_folder_position(*folder_id)?,
                    };
                    self.item_folders.insert(
                        (item_id.0, folder_id.0),
                        FolderState {
                            position: Some(position),
                            dirty: true,
                        },
                    );
                    if let Some(positions) = self.mixed_positions.get_mut(&folder_id.0) {
                        positions.insert((position, item_id.0));
                    } else {
                        let entry = self.folder_max_pos.entry(folder_id.0).or_insert(None);
                        *entry = Some(entry.map_or(position, |m| m.max(position)));
                    }
                    ChangeOp::RemoveFromFolder {
                        item_id: *item_id,
                        folder_id: *folder_id,
                    }
                };
                Ok(StoredInverse::plain(inverse))
            }
            ChangeOp::RemoveFromFolder { item_id, folder_id } => {
                self.ensure_item(*item_id)?;
                self.ensure_folder(*folder_id)?;
                let previous_position = self
                    .item_folders
                    .get(&(item_id.0, folder_id.0))
                    .and_then(|s| s.position);
                let inverse = if let Some(position) = previous_position {
                    if let Some(positions) = self.mixed_positions.get_mut(&folder_id.0) {
                        positions.remove(&(position, item_id.0));
                    }
                    self.item_folders.insert(
                        (item_id.0, folder_id.0),
                        FolderState {
                            position: None,
                            dirty: true,
                        },
                    );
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
                Ok(StoredInverse {
                    op: inverse,
                    restore: RestoreMeta {
                        folder_position: previous_position,
                        trashed_at_ms: None,
                    },
                })
            }
            ChangeOp::SetRating { item_id, rating } => {
                let item = self.ensure_item_mut(*item_id)?;
                let previous = item.rating(*item_id)?;
                item.rating_raw = i64::from(clamp_rating(*rating));
                item.dirty |= DIRTY_RATING;
                Ok(StoredInverse::plain(ChangeOp::SetRating {
                    item_id: *item_id,
                    rating: previous,
                }))
            }
            ChangeOp::SetContentRating { item_id, rating } => {
                let item = self.ensure_item_mut(*item_id)?;
                let previous = item.content_rating()?;
                item.content_rating_raw = rating.as_str().to_owned();
                item.dirty |= DIRTY_CONTENT_RATING;
                Ok(StoredInverse::plain(ChangeOp::SetContentRating {
                    item_id: *item_id,
                    rating: previous,
                }))
            }
            ChangeOp::SetFavourite { item_id, favourite } => {
                let item = self.ensure_item_mut(*item_id)?;
                let previous = item.favourite;
                item.favourite = *favourite;
                item.dirty |= DIRTY_FAVOURITE;
                Ok(StoredInverse::plain(ChangeOp::SetFavourite {
                    item_id: *item_id,
                    favourite: previous,
                }))
            }
            ChangeOp::SetSeen { item_id, seen } => {
                let item = self.ensure_item_mut(*item_id)?;
                let previous = item.seen;
                item.seen = *seen;
                item.dirty |= DIRTY_SEEN;
                Ok(StoredInverse::plain(ChangeOp::SetSeen {
                    item_id: *item_id,
                    seen: previous,
                }))
            }
            ChangeOp::SetAnnotation {
                item_id,
                annotation,
            } => {
                let item = self.ensure_item_mut(*item_id)?;
                let previous = item.annotation.clone();
                item.annotation = annotation.clone();
                item.dirty |= DIRTY_ANNOTATION;
                Ok(StoredInverse::plain(ChangeOp::SetAnnotation {
                    item_id: *item_id,
                    annotation: previous,
                }))
            }
            ChangeOp::RenameItem { item_id, name } => {
                let item = self.ensure_item_mut(*item_id)?;
                let previous = item.name.clone();
                item.name = name.clone();
                item.dirty |= DIRTY_NAME;
                Ok(StoredInverse::plain(ChangeOp::RenameItem {
                    item_id: *item_id,
                    name: previous,
                }))
            }
            ChangeOp::MoveToTrash { item_id } => {
                let item = self.ensure_item_mut(*item_id)?;
                if item.trashed_at_ms.is_some() {
                    return Err(PhoenixError::InvalidInput(format!(
                        "item {} is already in the trash",
                        item_id.0
                    )));
                }
                let trashed_at_ms = restore
                    .and_then(|meta| meta.trashed_at_ms)
                    .unwrap_or(timestamp_ms);
                item.trashed_at_ms = Some(trashed_at_ms);
                item.dirty |= DIRTY_TRASHED_AT;
                Ok(StoredInverse::plain(ChangeOp::RestoreFromTrash {
                    item_id: *item_id,
                }))
            }
            ChangeOp::RestoreFromTrash { item_id } => {
                let item = self.ensure_item_mut(*item_id)?;
                let Some(prev_ms) = item.trashed_at_ms else {
                    return Err(PhoenixError::InvalidInput(format!(
                        "item {} is not in the trash",
                        item_id.0
                    )));
                };
                item.trashed_at_ms = None;
                item.dirty |= DIRTY_TRASHED_AT;
                Ok(StoredInverse {
                    op: ChangeOp::MoveToTrash { item_id: *item_id },
                    restore: RestoreMeta {
                        folder_position: None,
                        trashed_at_ms: Some(prev_ms),
                    },
                })
            }
            ChangeOp::UpsertComment { .. } | ChangeOp::DeleteComment { .. } => {
                let inverse = apply_op(tx, op, restore, timestamp_ms, direction)?;
                Ok(StoredInverse::plain(inverse))
            }
        }
    }

    fn flush(&self, tx: &Transaction<'_>) -> Result<()> {
        let mut rating_updates: Vec<(u32, i64)> = Vec::new();
        let mut content_rating_updates: Vec<(u32, &str)> = Vec::new();
        let mut favourite_updates: Vec<(u32, i64)> = Vec::new();
        let mut seen_updates: Vec<(u32, i64)> = Vec::new();
        let mut annotation_updates: Vec<(u32, Option<&str>)> = Vec::new();
        let mut name_updates: Vec<(u32, &str)> = Vec::new();
        let mut trashed_updates: Vec<(u32, Option<i64>)> = Vec::new();

        for (&id, item) in &self.items {
            if item.dirty == 0 {
                continue;
            }
            if item.dirty & DIRTY_RATING != 0 {
                rating_updates.push((id, item.rating_raw));
            }
            if item.dirty & DIRTY_CONTENT_RATING != 0 {
                content_rating_updates.push((id, item.content_rating_raw.as_str()));
            }
            if item.dirty & DIRTY_FAVOURITE != 0 {
                favourite_updates.push((id, item.favourite as i64));
            }
            if item.dirty & DIRTY_SEEN != 0 {
                seen_updates.push((id, item.seen as i64));
            }
            if item.dirty & DIRTY_ANNOTATION != 0 {
                annotation_updates.push((id, item.annotation.as_deref()));
            }
            if item.dirty & DIRTY_NAME != 0 {
                name_updates.push((id, item.name.as_str()));
            }
            if item.dirty & DIRTY_TRASHED_AT != 0 {
                trashed_updates.push((id, item.trashed_at_ms));
            }
        }

        if !rating_updates.is_empty() {
            rating_updates.sort_unstable_by_key(|(id, _)| *id);
            let json = serde_json::to_string(&rating_updates)
                .map_err(|e| PhoenixError::Storage(format!("encode rating updates: {e}")))?;
            tx.prepare_cached(
                "UPDATE items
                 SET rating = json_extract(j.value, '$[1]')
                 FROM json_each(?1) AS j
                 WHERE items.id = json_extract(j.value, '$[0]')",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("set item rating: {e}")))?;
        }
        if !content_rating_updates.is_empty() {
            content_rating_updates.sort_unstable_by_key(|(id, _)| *id);
            let json = serde_json::to_string(&content_rating_updates).map_err(|e| {
                PhoenixError::Storage(format!("encode content_rating updates: {e}"))
            })?;
            tx.prepare_cached(
                "UPDATE items
                 SET content_rating = json_extract(j.value, '$[1]')
                 FROM json_each(?1) AS j
                 WHERE items.id = json_extract(j.value, '$[0]')",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("set item content rating: {e}")))?;
        }
        if !favourite_updates.is_empty() {
            favourite_updates.sort_unstable_by_key(|(id, _)| *id);
            let json = serde_json::to_string(&favourite_updates)
                .map_err(|e| PhoenixError::Storage(format!("encode favourite updates: {e}")))?;
            tx.prepare_cached(
                "UPDATE items
                 SET favourite = json_extract(j.value, '$[1]')
                 FROM json_each(?1) AS j
                 WHERE items.id = json_extract(j.value, '$[0]')",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("set item favourite: {e}")))?;
        }
        if !seen_updates.is_empty() {
            seen_updates.sort_unstable_by_key(|(id, _)| *id);
            let json = serde_json::to_string(&seen_updates)
                .map_err(|e| PhoenixError::Storage(format!("encode seen updates: {e}")))?;
            tx.prepare_cached(
                "UPDATE items
                 SET seen = json_extract(j.value, '$[1]')
                 FROM json_each(?1) AS j
                 WHERE items.id = json_extract(j.value, '$[0]')",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("set item seen: {e}")))?;
        }
        if !annotation_updates.is_empty() {
            annotation_updates.sort_unstable_by_key(|(id, _)| *id);
            let json = serde_json::to_string(&annotation_updates)
                .map_err(|e| PhoenixError::Storage(format!("encode annotation updates: {e}")))?;
            tx.prepare_cached(
                "UPDATE items
                 SET annotation = json_extract(j.value, '$[1]')
                 FROM json_each(?1) AS j
                 WHERE items.id = json_extract(j.value, '$[0]')",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("set item annotation: {e}")))?;
        }
        if !name_updates.is_empty() {
            name_updates.sort_unstable_by_key(|(id, _)| *id);
            let json = serde_json::to_string(&name_updates)
                .map_err(|e| PhoenixError::Storage(format!("encode name updates: {e}")))?;
            tx.prepare_cached(
                "UPDATE items
                 SET name = json_extract(j.value, '$[1]')
                 FROM json_each(?1) AS j
                 WHERE items.id = json_extract(j.value, '$[0]')",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("rename item: {e}")))?;
        }
        if !trashed_updates.is_empty() {
            trashed_updates.sort_unstable_by_key(|(id, _)| *id);
            let json = serde_json::to_string(&trashed_updates)
                .map_err(|e| PhoenixError::Storage(format!("encode trashed_at_ms updates: {e}")))?;
            tx.prepare_cached(
                "UPDATE items
                 SET trashed_at_ms = json_extract(j.value, '$[1]')
                 FROM json_each(?1) AS j
                 WHERE items.id = json_extract(j.value, '$[0]')",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("update item trash state: {e}")))?;
        }

        type TagUpsertRow<'a> = (u32, u32, i64, &'a str, i64, Option<u16>);
        let mut tag_deletes: Vec<[u32; 2]> = Vec::new();
        let mut tag_upserts: Vec<TagUpsertRow<'_>> = Vec::new();
        for (&(item_id, tag_id), state) in &self.item_tags {
            if !state.dirty {
                continue;
            }
            match &state.assignment {
                Some(a) => tag_upserts.push((
                    item_id,
                    tag_id,
                    a.suggested as i64,
                    a.provenance.source.as_str(),
                    a.provenance.updated_at_ms,
                    a.provenance.confidence_bps,
                )),
                None => tag_deletes.push([item_id, tag_id]),
            }
        }
        if !tag_deletes.is_empty() {
            tag_deletes.sort_unstable();
            let json = serde_json::to_string(&tag_deletes)
                .map_err(|e| PhoenixError::Storage(format!("encode tag deletes: {e}")))?;
            tx.prepare_cached(
                "DELETE FROM item_tags
                 WHERE (item_id, tag_id) IN (
                     SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                     FROM json_each(?1)
                 )",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("remove tag assignments: {e}")))?;
        }
        if !tag_upserts.is_empty() {
            tag_upserts.sort_unstable_by_key(|(item_id, tag_id, ..)| (*item_id, *tag_id));
            let json = serde_json::to_string(&tag_upserts)
                .map_err(|e| PhoenixError::Storage(format!("encode tag upserts: {e}")))?;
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
            .map_err(|e| PhoenixError::Storage(format!("upsert tag assignments: {e}")))?;
        }

        let mut folder_deletes: Vec<[u32; 2]> = Vec::new();
        let mut folder_upserts: Vec<(u32, u32, i64)> = Vec::new();
        for (&(item_id, folder_id), state) in &self.item_folders {
            if !state.dirty {
                continue;
            }
            match state.position {
                Some(pos) => folder_upserts.push((item_id, folder_id, pos)),
                None => folder_deletes.push([item_id, folder_id]),
            }
        }
        if !folder_deletes.is_empty() {
            folder_deletes.sort_unstable();
            let json = serde_json::to_string(&folder_deletes)
                .map_err(|e| PhoenixError::Storage(format!("encode folder deletes: {e}")))?;
            tx.prepare_cached(
                "DELETE FROM item_folders
                 WHERE (item_id, folder_id) IN (
                     SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                     FROM json_each(?1)
                 )",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("remove folder memberships: {e}")))?;
        }
        if !folder_upserts.is_empty() {
            folder_upserts.sort_unstable_by_key(|(item_id, folder_id, _)| (*item_id, *folder_id));
            let json = serde_json::to_string(&folder_upserts)
                .map_err(|e| PhoenixError::Storage(format!("encode folder upserts: {e}")))?;
            tx.prepare_cached(
                "INSERT INTO item_folders (item_id, folder_id, position)
                 SELECT
                     json_extract(value, '$[0]'),
                     json_extract(value, '$[1]'),
                     json_extract(value, '$[2]')
                 FROM json_each(?1)
                 WHERE true
                 ON CONFLICT(item_id, folder_id) DO UPDATE SET position = excluded.position",
            )
            .and_then(|mut s| s.execute([&json]))
            .map_err(|e| PhoenixError::Storage(format!("upsert folder memberships: {e}")))?;
        }

        Ok(())
    }
}

fn apply_ops_batch(
    tx: &Transaction<'_>,
    change_set_id: i64,
    timestamp_ms: i64,
    device_id: &str,
    ops: &[ChangeOp],
) -> Result<()> {
    let mut state = BatchState::load(tx, ops.iter())?;
    let mut log_pairs: Vec<[String; 2]> = Vec::with_capacity(ops.len());
    for op in ops {
        let stored_inverse = state.replay_op(tx, op, None, timestamp_ms, Direction::Forward)?;
        let fwd = serde_json::to_string(op)
            .map_err(|e| PhoenixError::Storage(format!("serialize forward op: {e}")))?;
        let inv = serde_json::to_string(&stored_inverse)
            .map_err(|e| PhoenixError::Storage(format!("serialize inverse op: {e}")))?;
        log_pairs.push([fwd, inv]);
    }
    state.flush(tx)?;
    let log_json = serde_json::to_string(&log_pairs)
        .map_err(|e| PhoenixError::Storage(format!("encode op_log batch: {e}")))?;
    tx.prepare_cached(
        "INSERT INTO op_log (change_set_id, timestamp_ms, device_id, forward_json, inverse_json)
         SELECT ?1, ?2, ?3, json_extract(value, '$[0]'), json_extract(value, '$[1]')
         FROM json_each(?4) ORDER BY key ASC",
    )
    .and_then(|mut s| s.execute(params![change_set_id, timestamp_ms, device_id, log_json]))
    .map_err(|e| PhoenixError::Storage(format!("append op_log batch: {e}")))?;
    Ok(())
}

fn undo_ops_batch(
    tx: &Transaction<'_>,
    expected: Option<Vec<ChangeOp>>,
    entries: &[StoredEntry],
) -> Result<()> {
    if let Some(ref ops) = expected
        && ops.len() != entries.len()
    {
        return Err(invalid_history());
    }
    let mut state = BatchState::load(
        tx,
        entries
            .iter()
            .map(|entry| &entry.inverse.op)
            .chain(expected.iter().flat_map(|ops| ops.iter())),
    )?;
    if let Some(ops) = expected {
        preflight_assistant_with(ops, entries, |written| state.check_assistant_write(written))?;
    }
    for entry in entries {
        state.replay_op(
            tx,
            &entry.inverse.op,
            Some(&entry.inverse.restore),
            entry.timestamp_ms,
            Direction::Undo,
        )?;
    }
    state.flush(tx)?;
    Ok(())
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

fn item_favourite(tx: &Transaction<'_>, item_id: ItemId) -> Result<bool> {
    let value: i64 = tx
        .prepare_cached("SELECT favourite FROM items WHERE id = ?1")
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("read item favourite: {e}")))?;
    Ok(value != 0)
}

fn item_seen(tx: &Transaction<'_>, item_id: ItemId) -> Result<bool> {
    let value: i64 = tx
        .prepare_cached("SELECT seen FROM items WHERE id = ?1")
        .and_then(|mut s| s.query_row([item_id.0], |row| row.get(0)))
        .map_err(|e| PhoenixError::Storage(format!("read item seen: {e}")))?;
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
        let decoded: Vec<ChangeOp> = serde_json::from_str(&stored_ops).unwrap();
        assert_eq!(decoded, ops);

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

    fn seed_bulk_db(num_items: u32, num_tags: u32, num_folders: u32) -> PhoenixDb {
        let db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let conn = db.conn();
        conn.execute_batch("BEGIN").unwrap();
        {
            let mut item_stmt = conn
                .prepare(
                    "INSERT INTO items
                         (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                          rating, content_rating, favourite, seen, annotation, tags_text)
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 1000, 1000, 0, 'unrated', 0, 0, NULL, '')",
                )
                .unwrap();
            for i in 1..=num_items {
                item_stmt
                    .execute(params![i, format!("EAGLE{i:08}"), format!("item_{i}")])
                    .unwrap();
            }
            let mut tag_stmt = conn
                .prepare("INSERT INTO tags (id, name, group_id) VALUES (?1, ?2, NULL)")
                .unwrap();
            for t in 1..=num_tags {
                tag_stmt.execute(params![t, format!("tag_{t}")]).unwrap();
            }
            let mut folder_stmt = conn
                .prepare(
                    "INSERT INTO folders (id, eagle_id, parent_id, name, modified_at_ms, sort_order)
                     VALUES (?1, ?2, NULL, ?3, 0, 0)",
                )
                .unwrap();
            for f in 1..=num_folders {
                folder_stmt
                    .execute(params![f, format!("FOLD{f:08}"), format!("folder_{f}")])
                    .unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
        db
    }

    /// Counts SQLite statement executions (`SQLITE_TRACE_STMT`) during `f(db)`.
    fn count_sql_statements<R>(
        db: &mut PhoenixDb,
        f: impl FnOnce(&mut PhoenixDb) -> R,
    ) -> (R, usize) {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let counter = Arc::new(AtomicUsize::new(0));
        let captured = Arc::clone(&counter);
        db.conn_mut()
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |event: TraceEvent<'_>| {
                    // SQLite prefixes trigger sub-statements with "-- ".
                    if let TraceEvent::Stmt(_, sql) = event
                        && !sql.starts_with("-- ")
                    {
                        captured.fetch_add(1, Ordering::Relaxed);
                    }
                }),
            )
            .unwrap();
        let result = f(db);
        db.conn_mut()
            .trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
        (result, counter.load(Ordering::Relaxed))
    }

    /// Sequential per-op baseline used for equivalence and benchmark comparisons.
    fn apply_sequential_baseline(
        db: &mut PhoenixDb,
        change_set: &ChangeSet,
        device_id: &str,
    ) -> Result<OpOutcome> {
        validate_device_id(device_id)?;
        let change_set_id = id_to_i64(change_set.id.0)?;
        let ops_json = serde_json::to_string(&change_set.ops)
            .map_err(|e| PhoenixError::Storage(format!("serialize change set ops: {e}")))?;
        let tx = begin(db.conn_mut())?;
        tx.execute(
            "INSERT INTO change_sets (id, summary, actor, created_at_ms, state, ops_json)
             VALUES (?1, ?2, ?3, ?4, 'applied', ?5)
             ON CONFLICT(id) DO UPDATE SET
                 summary = excluded.summary,
                 actor = excluded.actor,
                 created_at_ms = excluded.created_at_ms,
                 state = excluded.state,
                 ops_json = excluded.ops_json",
            params![
                change_set_id,
                change_set.summary,
                change_set.actor,
                change_set.created_at_ms,
                ops_json,
            ],
        )
        .map_err(|e| PhoenixError::Storage(format!("persist change set: {e}")))?;
        for op in &change_set.ops {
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
            let forward_json = serde_json::to_string(op).unwrap();
            let inverse_json = serde_json::to_string(&stored_inverse).unwrap();
            tx.execute(
                "INSERT INTO op_log (change_set_id, timestamp_ms, device_id, forward_json, inverse_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    change_set_id,
                    change_set.created_at_ms,
                    device_id,
                    forward_json,
                    inverse_json,
                ],
            )
            .map_err(|e| PhoenixError::Storage(format!("append op_log entry: {e}")))?;
        }
        let outcome = finish_ops(&tx, change_set.ops.iter())?;
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit change set: {e}")))?;
        Ok(outcome)
    }

    fn undo_sequential_baseline(
        db: &mut PhoenixDb,
        id: ChangeSetId,
        device_id: &str,
    ) -> Result<OpOutcome> {
        validate_device_id(device_id)?;
        let change_set_id = id_to_i64(id.0)?;
        let tx = begin(db.conn_mut())?;
        let entries = read_inverse_entries(&tx, change_set_id, None)?;
        for entry in &entries {
            apply_op(
                &tx,
                &entry.inverse.op,
                Some(&entry.inverse.restore),
                entry.timestamp_ms,
                Direction::Undo,
            )?;
        }
        tx.execute(
            "UPDATE change_sets SET state = 'undone' WHERE id = ?1",
            [change_set_id],
        )
        .map_err(|e| PhoenixError::Storage(format!("mark change set undone: {e}")))?;
        let outcome = finish_ops(&tx, entries.iter().map(|entry| &entry.inverse.op))?;
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit undo: {e}")))?;
        Ok(outcome)
    }

    fn raw_op_log_payloads(db: &PhoenixDb) -> Vec<(String, String)> {
        let mut stmt = db
            .conn()
            .prepare("SELECT forward_json, inverse_json FROM op_log ORDER BY seq ASC")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }

    fn fts_search_ids(db: &PhoenixDb, query: &str) -> Vec<i64> {
        let mut stmt = db
            .conn()
            .prepare("SELECT rowid FROM items_fts WHERE items_fts MATCH ?1 ORDER BY rowid")
            .unwrap();
        stmt.query_map([query], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn batched_assistant_preflight_detects_conflicts_and_missing_targets() {
        let setup = || {
            let mut db = seed_bulk_db(4, 3, 2);
            seed_assignment(&db, 2, 2, false, "user", 10, None);
            db.conn()
                .execute("UPDATE items SET tags_text = 'tag_2' WHERE id = 2", [])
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
    fn mixed_folder_max_tracks_ties_removal_and_untouched_members() {
        let mut db = seed_bulk_db(5, 0, 1);
        for (id, pos) in [(1, 10), (2, 10), (3, 4)] {
            seed_folder_membership(&db, id, 1, pos);
        }
        let before = folder_links(&db);
        let remove = |id| ChangeOp::RemoveFromFolder {
            item_id: ItemId(id),
            folder_id: FolderId(1),
        };
        let add = |id| ChangeOp::AddToFolder {
            item_id: ItemId(id),
            folder_id: FolderId(1),
        };
        let cs = change_set(
            1,
            100,
            vec![remove(1), add(4), remove(2), remove(4), add(5)],
        );
        let outcome = db.apply_and_stamp(&cs, "dev").unwrap();
        assert_eq!(outcome.count, 5);
        assert_eq!(outcome.modified.len(), 4);
        assert_eq!(
            db.conn()
                .query_row(
                    "SELECT position FROM item_folders WHERE item_id = 5",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            5
        );
        db.undo_and_stamp(cs.id, "dev").unwrap();
        assert_eq!(folder_links(&db), before);
        seed_folder_membership(&db, 4, 1, i64::MAX);
        let before = folder_links(&db);
        let cs = change_set(2, 200, vec![remove(1), add(5)]);
        assert!(db.apply_and_stamp(&cs, "dev").is_err());
        assert_eq!(folder_links(&db), before);
    }

    #[test]
    fn bulk_duplicate_targets_match_sequential_execution_and_fts() {
        use phoenix_core::comment::{CommentAnchor, ItemComment};

        let build_db = || {
            let db = seed_bulk_db(4, 3, 2);
            seed_assignment(&db, 1, 1, true, "seed", 10, Some(5000));
            seed_folder_membership(&db, 1, 1, 0);
            seed_folder_membership(&db, 2, 1, 5);
            db.conn()
                .execute("UPDATE items SET tags_text = 'tag_1' WHERE id = 1", [])
                .unwrap();
            db
        };

        let comment = ItemComment {
            id: "CMT001".into(),
            item_id: ItemId(1),
            anchor: CommentAnchor::Item,
            text: "batch comment".into(),
            created_at_ms: 100,
            modified_at_ms: 100,
            eagle_extra_json: None,
        };

        let ops = vec![
            // Add then remove a new tag on same item
            ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(2),
                suggested: true,
                provenance: provenance("auto", 100, Some(8000)),
            },
            ChangeOp::RemoveTag {
                item_id: ItemId(1),
                tag_id: TagId(2),
            },
            // Remove then re-add an existing tag on same item
            ChangeOp::RemoveTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
            },
            ChangeOp::AddTag {
                item_id: ItemId(1),
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("user", 200, None),
            },
            // Add suggested tag then accept it in same batch
            ChangeOp::AddTag {
                item_id: ItemId(2),
                tag_id: TagId(3),
                suggested: true,
                provenance: provenance("ai", 300, Some(9100)),
            },
            ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(2),
                tag_id: TagId(3),
            },
            // Remove max-position item (2, pos=5) from folder 1, then add item 3 and item 4
            // (next positions must be 1 and 2, NOT 6 and 7!)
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
            // Remove and re-add same item to folder 1 (gets position 3)
            ChangeOp::RemoveFromFolder {
                item_id: ItemId(1),
                folder_id: FolderId(1),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(1),
            },
            // Multiple adds to empty folder 2 (positions 0 and 1)
            ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(2),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(2),
                folder_id: FolderId(2),
            },
            // Duplicate AddToFolder on already-present item (no-op)
            ChangeOp::AddToFolder {
                item_id: ItemId(1),
                folder_id: FolderId(2),
            },
            // Repeated scalar updates on same item
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 9,
            },
            ChangeOp::SetRating {
                item_id: ItemId(1),
                rating: 3,
            },
            ChangeOp::SetContentRating {
                item_id: ItemId(1),
                rating: ContentRating::Safe,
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
                annotation: Some("alpha note".into()),
            },
            ChangeOp::SetAnnotation {
                item_id: ItemId(1),
                annotation: Some("nebula_annotation".into()),
            },
            ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "zephyr_renamed".into(),
            },
            // Trash then restore on same item
            ChangeOp::MoveToTrash { item_id: ItemId(3) },
            ChangeOp::RestoreFromTrash { item_id: ItemId(3) },
            // Mixed comment op inside batch
            ChangeOp::UpsertComment {
                comment: comment.clone(),
            },
        ];

        let cs = change_set(500, 50_000, ops);
        let mut batched_db = build_db();
        let mut seq_db = build_db();

        let batched_out = batched_db.apply_and_stamp(&cs, "dev-1").unwrap();
        let seq_out = apply_sequential_baseline(&mut seq_db, &cs, "dev-1").unwrap();

        assert_eq!(batched_out.count, seq_out.count);
        assert_eq!(snapshot(&batched_db), snapshot(&seq_db));
        assert_eq!(
            raw_op_log_payloads(&batched_db),
            raw_op_log_payloads(&seq_db)
        );
        assert_eq!(
            crate::comments::list_comments(batched_db.conn(), ItemId(1)).unwrap(),
            vec![comment]
        );
        // Verify FTS5 trigger stayed in sync for rename, annotation, and tags_text
        assert_eq!(fts_search_ids(&batched_db, "zephyr_renamed"), vec![1]);
        assert_eq!(fts_search_ids(&batched_db, "nebula_annotation"), vec![1]);
        assert_eq!(fts_search_ids(&batched_db, "tag_3"), vec![2]);

        // Undo both and verify identical restored state
        let batched_undo = batched_db
            .undo_and_stamp(ChangeSetId(500), "dev-1")
            .unwrap();
        let seq_undo = undo_sequential_baseline(&mut seq_db, ChangeSetId(500), "dev-1").unwrap();

        assert_eq!(batched_undo.count, seq_undo.count);
        assert_eq!(snapshot(&batched_db), snapshot(&seq_db));
        assert!(
            crate::comments::list_comments(batched_db.conn(), ItemId(1))
                .unwrap()
                .is_empty()
        );
        assert!(fts_search_ids(&batched_db, "zephyr_renamed").is_empty());
        assert!(fts_search_ids(&batched_db, "nebula_annotation").is_empty());
        assert!(fts_search_ids(&batched_db, "tag_3").is_empty());
    }

    fn build_mixed_ops(
        count: usize,
        num_items: u32,
        num_tags: u32,
        num_folders: u32,
    ) -> Vec<ChangeOp> {
        let mut ops = Vec::with_capacity(count);
        for i in 0..count {
            let item_id = ItemId((i as u32 % num_items) + 1);
            let tag_id = TagId((i as u32 % num_tags) + 1);
            let folder_id = FolderId((i as u32 % num_folders) + 1);
            let op = match i % 10 {
                0 => ChangeOp::AddTag {
                    item_id,
                    tag_id,
                    suggested: false,
                    provenance: provenance("auto-filing", 1000 + i as i64, None),
                },
                1 => ChangeOp::AddToFolder { item_id, folder_id },
                2 => ChangeOp::SetRating {
                    item_id,
                    rating: ((i % 5) + 1) as u8,
                },
                3 => ChangeOp::SetContentRating {
                    item_id,
                    rating: ContentRating::Safe,
                },
                4 => ChangeOp::SetFavourite {
                    item_id,
                    favourite: true,
                },
                5 => ChangeOp::SetSeen {
                    item_id,
                    seen: true,
                },
                6 => ChangeOp::SetAnnotation {
                    item_id,
                    annotation: Some(format!("note_{i}")),
                },
                7 => ChangeOp::RenameItem {
                    item_id,
                    name: format!("renamed_{i}"),
                },
                8 => ChangeOp::AddTag {
                    item_id,
                    tag_id: TagId(((i as u32 + 1) % num_tags) + 1),
                    suggested: true,
                    provenance: provenance("ai:v1", 2000 + i as i64, Some(8500)),
                },
                _ => ChangeOp::MoveToTrash { item_id },
            };
            ops.push(op);
        }
        ops
    }

    #[test]
    fn bulk_apply_and_undo_query_count_is_constant_independent_of_k() {
        let mut db = seed_bulk_db(250, 5, 3);

        // Warm up the prepared statement cache
        let warm_cs = change_set(1, 10_000, build_mixed_ops(10, 250, 5, 3));
        db.apply_and_stamp(&warm_cs, "dev").unwrap();
        db.undo_and_stamp(ChangeSetId(1), "dev").unwrap();

        let cs_20 = change_set(2, 20_000, build_mixed_ops(20, 250, 5, 3));
        let (res_20, apply_stmts_20) =
            count_sql_statements(&mut db, |db| db.apply_and_stamp(&cs_20, "dev"));
        res_20.unwrap();
        let (undo_res_20, undo_stmts_20) =
            count_sql_statements(&mut db, |db| db.undo_and_stamp(ChangeSetId(2), "dev"));
        undo_res_20.unwrap();

        let cs_200 = change_set(3, 30_000, build_mixed_ops(200, 250, 5, 3));
        let (res_200, apply_stmts_200) =
            count_sql_statements(&mut db, |db| db.apply_and_stamp(&cs_200, "dev"));
        res_200.unwrap();
        let (undo_res_200, undo_stmts_200) =
            count_sql_statements(&mut db, |db| db.undo_and_stamp(ChangeSetId(3), "dev"));
        undo_res_200.unwrap();

        assert_eq!(
            apply_stmts_200, apply_stmts_20,
            "bulk apply statement count must be independent of K"
        );
        assert_eq!(
            undo_stmts_200, undo_stmts_20,
            "bulk undo statement count must be independent of K"
        );
        assert!(
            apply_stmts_200 <= 30,
            "expected bounded apply statements <= 30, got {apply_stmts_200}"
        );
        assert!(
            undo_stmts_200 <= 30,
            "expected bounded undo statements <= 30, got {undo_stmts_200}"
        );

        // Verify zero unprepared statements are compiled inside the op loop on a warm cache:
        // authorizer fires only during SQL compilation (e.g. BEGIN/COMMIT/next_item_stamp),
        // so compilation actions must be identical for K=20 and K=200.
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let compiles = Arc::new(AtomicUsize::new(0));
        let compiles_clone = Arc::clone(&compiles);
        db.conn_mut()
            .authorizer(Some(move |_ctx: rusqlite::hooks::AuthContext<'_>| {
                compiles_clone.fetch_add(1, Ordering::Relaxed);
                rusqlite::hooks::Authorization::Allow
            }))
            .unwrap();

        // Warm up after attaching authorizer (SQLite re-validates cached statements once on
        // authorizer change).
        let cs_warm_notags = change_set(
            4,
            40_000,
            (1..=20)
                .map(|id| ChangeOp::SetRating {
                    item_id: ItemId(id),
                    rating: 4,
                })
                .collect(),
        );
        db.apply_and_stamp(&cs_warm_notags, "dev").unwrap();
        db.undo_and_stamp(ChangeSetId(4), "dev").unwrap();
        compiles.store(0, Ordering::Relaxed);

        let cs_notags_20 = change_set(
            5,
            50_000,
            (1..=20)
                .map(|id| ChangeOp::SetRating {
                    item_id: ItemId(id),
                    rating: 5,
                })
                .collect(),
        );
        db.apply_and_stamp(&cs_notags_20, "dev").unwrap();
        db.undo_and_stamp(ChangeSetId(5), "dev").unwrap();
        let compiles_20 = compiles.swap(0, Ordering::Relaxed);

        let cs_notags_200 = change_set(
            6,
            60_000,
            (1..=200)
                .map(|id| ChangeOp::SetRating {
                    item_id: ItemId(id),
                    rating: 5,
                })
                .collect(),
        );
        db.apply_and_stamp(&cs_notags_200, "dev").unwrap();
        db.undo_and_stamp(ChangeSetId(6), "dev").unwrap();
        let compiles_200 = compiles.load(Ordering::Relaxed);

        db.conn_mut()
            .authorizer(
                None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
            )
            .unwrap();
        assert_eq!(
            compiles_200, compiles_20,
            "warm bulk apply+undo should compile zero unprepared SQLite statements per op"
        );
    }

    #[test]
    fn assistant_bulk_undo_preflight_rejects_modified_item_in_constant_queries() {
        let mut db = seed_bulk_db(100, 2, 2);
        let ops: Vec<ChangeOp> = (1..=100)
            .map(|id| match id % 4 {
                0 => ChangeOp::SetRating {
                    item_id: ItemId(id),
                    rating: 4,
                },
                1 => ChangeOp::SetFavourite {
                    item_id: ItemId(id),
                    favourite: true,
                },
                2 => ChangeOp::AddTag {
                    item_id: ItemId(id),
                    tag_id: TagId(1),
                    suggested: false,
                    provenance: provenance("assistant", 100, None),
                },
                _ => ChangeOp::AddToFolder {
                    item_id: ItemId(id),
                    folder_id: FolderId(1),
                },
            })
            .collect();
        let id = apply_as(&mut db, 77, "assistant", ops);
        let before = snapshot(&db);

        // Externally modify one item after the assistant edit
        execute_sql(&db, "UPDATE items SET rating = 1 WHERE id = 52");
        let after_edit = snapshot(&db);

        let (result, stmts) = count_sql_statements(&mut db, |db| db.undo_change_set(id, "dev"));
        match result {
            Err(PhoenixError::InvalidInput(msg)) => {
                assert_eq!(
                    msg,
                    "An item changed after this assistant edit. The newer edit was kept."
                );
            }
            other => panic!("expected assistant conflict InvalidInput, got {other:?}"),
        }
        assert_eq!(snapshot(&db), after_edit);
        assert_ne!(snapshot(&db), before);
        assert!(
            stmts <= 15,
            "assistant bulk undo preflight must not issue per-op lookups (got {stmts} statements)"
        );
    }

    #[test]
    fn bulk_queries_use_indexes_in_query_plan() {
        let db = seed_bulk_db(10, 2, 2);
        let plan = |sql: &str| -> String {
            let mut stmt = db
                .conn()
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect::<Vec<_>>()
                .join(" | ")
        };

        let update_plan = plan(
            "UPDATE items SET rating = json_extract(j.value, '$[1]')
             FROM json_each('[[1,5]]') AS j
             WHERE items.id = json_extract(j.value, '$[0]')",
        );
        assert!(
            update_plan.contains("SEARCH items USING INTEGER PRIMARY KEY"),
            "expected PK search for bulk items update, got: {update_plan}"
        );

        let tag_delete_plan = plan(
            "DELETE FROM item_tags
             WHERE (item_id, tag_id) IN (
                 SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                 FROM json_each('[[1,1]]')
             )",
        );
        assert!(
            tag_delete_plan.contains("SEARCH item_tags USING PRIMARY KEY"),
            "expected PK search for bulk item_tags delete, got: {tag_delete_plan}"
        );
    }

    #[test]
    fn benchmark_1000_op_mixed_bulk_apply_and_undo() {
        use std::time::Instant;

        let ops = build_mixed_ops(1_000, 1_000, 10, 5);
        let cs = change_set(900, 900_000, ops);

        let mut baseline_db = seed_bulk_db(1_000, 10, 5);
        let mut batched_db = seed_bulk_db(1_000, 10, 5);

        // Baseline sequential apply + undo
        let t0 = Instant::now();
        let (base_apply_res, base_apply_stmts) = count_sql_statements(&mut baseline_db, |db| {
            apply_sequential_baseline(db, &cs, "bench")
        });
        let base_apply_dur = t0.elapsed();
        base_apply_res.unwrap();

        let t1 = Instant::now();
        let (base_undo_res, base_undo_stmts) = count_sql_statements(&mut baseline_db, |db| {
            undo_sequential_baseline(db, ChangeSetId(900), "bench")
        });
        let base_undo_dur = t1.elapsed();
        base_undo_res.unwrap();

        // Batched apply + undo
        let t2 = Instant::now();
        let (batch_apply_res, batch_apply_stmts) =
            count_sql_statements(&mut batched_db, |db| db.apply_and_stamp(&cs, "bench"));
        let batch_apply_dur = t2.elapsed();
        batch_apply_res.unwrap();

        let t3 = Instant::now();
        let (batch_undo_res, batch_undo_stmts) = count_sql_statements(&mut batched_db, |db| {
            db.undo_and_stamp(ChangeSetId(900), "bench")
        });
        let batch_undo_dur = t3.elapsed();
        batch_undo_res.unwrap();

        eprintln!(
            "1000-op mixed bulk benchmark:\n  apply: baseline={:?} ({} stmts) vs batched={:?} ({} stmts)\n  undo:  baseline={:?} ({} stmts) vs batched={:?} ({} stmts)",
            base_apply_dur,
            base_apply_stmts,
            batch_apply_dur,
            batch_apply_stmts,
            base_undo_dur,
            base_undo_stmts,
            batch_undo_dur,
            batch_undo_stmts,
        );

        assert_eq!(snapshot(&batched_db), snapshot(&baseline_db));
        assert!(
            base_apply_stmts > 3_000 && batch_apply_stmts < 35,
            "expected massive statement reduction on apply: baseline={base_apply_stmts}, batched={batch_apply_stmts}"
        );
        assert!(
            base_undo_stmts > 3_000 && batch_undo_stmts < 35,
            "expected massive statement reduction on undo: baseline={base_undo_stmts}, batched={batch_undo_stmts}"
        );
    }
}
