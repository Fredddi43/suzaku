//! ChangeSet execution, 90-day rolling `op_log` + orphan `change_sets` pruning, and atomic undo
//! (D3, D12, D16, D17).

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

        if can_batch_trash_ops(&change_set.ops) {
            apply_trash_ops_batch(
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
            .query_row(
                "SELECT state, CASE WHEN actor IN ('assistant','mobile-assistant') THEN ops_json END
                 FROM change_sets WHERE id = ?1",
                [change_set_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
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
fn read_inverse_entries(
    tx: &Transaction<'_>,
    change_set_id: i64,
    expected: Option<&[ChangeOp]>,
) -> Result<Vec<StoredEntry>> {
    let mut stmt = tx
        .prepare(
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
    if ops.len() != entries.len() {
        return Err(invalid_history());
    }
    let mut restored = std::collections::HashMap::new();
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
        check_assistant_write(tx, &written)?;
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
            tx.execute(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(item_id, tag_id) DO UPDATE SET
                     suggested = excluded.suggested,
                     source = excluded.source,
                     updated_at_ms = excluded.updated_at_ms,
                     confidence_bps = excluded.confidence_bps",
                params![
                    item_id.0,
                    tag_id.0,
                    *suggested as i64,
                    provenance.source,
                    provenance.updated_at_ms,
                    provenance.confidence_bps,
                ],
            )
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
            tx.execute(
                "DELETE FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
                params![item_id.0, tag_id.0],
            )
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
            tx.execute(
                "UPDATE item_tags SET suggested = 0 WHERE item_id = ?1 AND tag_id = ?2",
                params![item_id.0, tag_id.0],
            )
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
                    .query_row(
                        "SELECT COALESCE(MAX(position) + 1, 0) FROM item_folders WHERE folder_id = ?1",
                        [folder_id.0],
                        |row| row.get(0),
                    )
                    .map_err(|e| PhoenixError::Storage(format!("next folder position: {e}")))?,
            };
            tx.execute(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?3)
                 ON CONFLICT(item_id, folder_id) DO NOTHING",
                params![item_id.0, folder_id.0, position],
            )
            .map_err(|e| PhoenixError::Storage(format!("add item to folder: {e}")))?;
            Ok(inverse)
        }
        ChangeOp::RemoveFromFolder { item_id, folder_id } => {
            ensure_item(tx, *item_id)?;
            ensure_folder(tx, *folder_id)?;
            let previous_position = folder_membership_position(tx, *item_id, *folder_id)?;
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
            tx.execute(
                "DELETE FROM item_folders WHERE item_id = ?1 AND folder_id = ?2",
                params![item_id.0, folder_id.0],
            )
            .map_err(|e| PhoenixError::Storage(format!("remove item from folder: {e}")))?;
            Ok(inverse)
        }
        ChangeOp::SetRating { item_id, rating } => {
            ensure_item(tx, *item_id)?;
            let previous = item_rating(tx, *item_id)?;
            tx.execute(
                "UPDATE items SET rating = ?1 WHERE id = ?2",
                params![clamp_rating(*rating), item_id.0],
            )
            .map_err(|e| PhoenixError::Storage(format!("set item rating: {e}")))?;
            Ok(ChangeOp::SetRating {
                item_id: *item_id,
                rating: previous,
            })
        }
        ChangeOp::SetContentRating { item_id, rating } => {
            ensure_item(tx, *item_id)?;
            let previous = item_content_rating(tx, *item_id)?;
            tx.execute(
                "UPDATE items SET content_rating = ?1 WHERE id = ?2",
                params![rating.as_str(), item_id.0],
            )
            .map_err(|e| PhoenixError::Storage(format!("set item content rating: {e}")))?;
            Ok(ChangeOp::SetContentRating {
                item_id: *item_id,
                rating: previous,
            })
        }
        ChangeOp::SetFavourite { item_id, favourite } => {
            ensure_item(tx, *item_id)?;
            let previous = item_flag(tx, *item_id, "favourite")?;
            tx.execute(
                "UPDATE items SET favourite = ?1 WHERE id = ?2",
                params![*favourite as i64, item_id.0],
            )
            .map_err(|e| PhoenixError::Storage(format!("set item favourite: {e}")))?;
            Ok(ChangeOp::SetFavourite {
                item_id: *item_id,
                favourite: previous,
            })
        }
        ChangeOp::SetSeen { item_id, seen } => {
            ensure_item(tx, *item_id)?;
            let previous = item_flag(tx, *item_id, "seen")?;
            tx.execute(
                "UPDATE items SET seen = ?1 WHERE id = ?2",
                params![*seen as i64, item_id.0],
            )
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
            tx.execute(
                "UPDATE items SET annotation = ?1 WHERE id = ?2",
                params![annotation.as_deref(), item_id.0],
            )
            .map_err(|e| PhoenixError::Storage(format!("set item annotation: {e}")))?;
            Ok(ChangeOp::SetAnnotation {
                item_id: *item_id,
                annotation: previous,
            })
        }
        ChangeOp::RenameItem { item_id, name } => {
            ensure_item(tx, *item_id)?;
            let previous = item_name(tx, *item_id)?;
            tx.execute(
                "UPDATE items SET name = ?1 WHERE id = ?2",
                params![name, item_id.0],
            )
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

fn can_batch_trash_ops(ops: &[ChangeOp]) -> bool {
    if ops.len() <= 1 {
        return false;
    }
    let mut seen = std::collections::HashSet::with_capacity(ops.len());
    for op in ops {
        match op {
            ChangeOp::MoveToTrash { item_id } | ChangeOp::RestoreFromTrash { item_id } => {
                if !seen.insert(item_id.0) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn apply_trash_ops_batch(
    tx: &Transaction<'_>,
    change_set_id: i64,
    timestamp_ms: i64,
    device_id: &str,
    ops: &[ChangeOp],
) -> Result<()> {
    let ids: Vec<u32> = ops
        .iter()
        .map(|op| match op {
            ChangeOp::MoveToTrash { item_id } | ChangeOp::RestoreFromTrash { item_id } => item_id.0,
            _ => unreachable!(),
        })
        .collect();
    let ids_json = serde_json::to_string(&ids)
        .map_err(|e| PhoenixError::Storage(format!("encode trash batch ids: {e}")))?;
    let mut state_map: std::collections::HashMap<u32, Option<i64>> =
        std::collections::HashMap::with_capacity(ids.len());
    {
        let mut stmt = tx
            .prepare_cached(
                "SELECT id, trashed_at_ms FROM items WHERE id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(|e| PhoenixError::Storage(format!("prepare trash batch lookup: {e}")))?;
        let rows = stmt
            .query_map([&ids_json], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, Option<i64>>(1)?))
            })
            .map_err(|e| PhoenixError::Storage(format!("read trash batch lookup: {e}")))?;
        for row in rows {
            let (id, trashed_at) =
                row.map_err(|e| PhoenixError::Storage(format!("read trash batch row: {e}")))?;
            state_map.insert(id, trashed_at);
        }
    }

    let mut to_trash = Vec::new();
    let mut to_restore = Vec::new();
    let mut log_pairs: Vec<[String; 2]> = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            ChangeOp::MoveToTrash { item_id } => {
                let Some(previous) = state_map.get(&item_id.0).copied() else {
                    return Err(PhoenixError::NotFound(format!("item {}", item_id.0)));
                };
                if previous.is_some() {
                    return Err(PhoenixError::InvalidInput(format!(
                        "item {} is already in the trash",
                        item_id.0
                    )));
                }
                to_trash.push(item_id.0);
                let stored_inverse =
                    StoredInverse::plain(ChangeOp::RestoreFromTrash { item_id: *item_id });
                let fwd = serde_json::to_string(op)
                    .map_err(|e| PhoenixError::Storage(format!("serialize forward op: {e}")))?;
                let inv = serde_json::to_string(&stored_inverse)
                    .map_err(|e| PhoenixError::Storage(format!("serialize inverse op: {e}")))?;
                log_pairs.push([fwd, inv]);
            }
            ChangeOp::RestoreFromTrash { item_id } => {
                let Some(previous) = state_map.get(&item_id.0).copied() else {
                    return Err(PhoenixError::NotFound(format!("item {}", item_id.0)));
                };
                let Some(prev_ms) = previous else {
                    return Err(PhoenixError::InvalidInput(format!(
                        "item {} is not in the trash",
                        item_id.0
                    )));
                };
                to_restore.push(item_id.0);
                let stored_inverse = StoredInverse {
                    op: ChangeOp::MoveToTrash { item_id: *item_id },
                    restore: RestoreMeta {
                        folder_position: None,
                        trashed_at_ms: Some(prev_ms),
                    },
                };
                let fwd = serde_json::to_string(op)
                    .map_err(|e| PhoenixError::Storage(format!("serialize forward op: {e}")))?;
                let inv = serde_json::to_string(&stored_inverse)
                    .map_err(|e| PhoenixError::Storage(format!("serialize inverse op: {e}")))?;
                log_pairs.push([fwd, inv]);
            }
            _ => unreachable!(),
        }
    }

    if !to_trash.is_empty() {
        let json = serde_json::to_string(&to_trash)
            .map_err(|e| PhoenixError::Storage(format!("encode to_trash ids: {e}")))?;
        tx.prepare_cached(
            "UPDATE items SET trashed_at_ms = ?1 WHERE id IN (SELECT value FROM json_each(?2))",
        )
        .and_then(|mut s| s.execute(params![timestamp_ms, json]))
        .map_err(|e| PhoenixError::Storage(format!("move items to trash: {e}")))?;
    }
    if !to_restore.is_empty() {
        let json = serde_json::to_string(&to_restore)
            .map_err(|e| PhoenixError::Storage(format!("encode to_restore ids: {e}")))?;
        tx.prepare_cached(
            "UPDATE items SET trashed_at_ms = NULL WHERE id IN (SELECT value FROM json_each(?1))",
        )
        .and_then(|mut s| s.execute([json]))
        .map_err(|e| PhoenixError::Storage(format!("restore items from trash: {e}")))?;
    }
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
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM folders WHERE id = ?1)",
            [folder_id.0],
            |row| row.get(0),
        )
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
    tx.query_row(
        "SELECT suggested, source, updated_at_ms, confidence_bps
         FROM item_tags WHERE item_id = ?1 AND tag_id = ?2",
        params![item_id.0, tag_id.0],
        |row| {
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
        },
    )
    .optional()
    .map_err(|e| PhoenixError::Storage(format!("read tag assignment: {e}")))
}

fn folder_membership_position(
    tx: &Transaction<'_>,
    item_id: ItemId,
    folder_id: FolderId,
) -> Result<Option<i64>> {
    tx.query_row(
        "SELECT position FROM item_folders WHERE item_id = ?1 AND folder_id = ?2",
        params![item_id.0, folder_id.0],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| PhoenixError::Storage(format!("read folder membership position: {e}")))
}

fn finish_ops<'a>(
    tx: &Transaction<'_>,
    ops: impl Iterator<Item = &'a ChangeOp>,
) -> Result<OpOutcome> {
    let mut items = Vec::new();
    let mut tags = Vec::new();
    for op in ops {
        items.push(op.item_id());
        if matches!(op, ChangeOp::AddTag { .. } | ChangeOp::RemoveTag { .. }) {
            tags.push(op.item_id());
        }
    }
    Ok(OpOutcome {
        count: items.len() as u32,
        modified: crate::tags::finish_item_edits(tx, &items, &tags)?,
    })
}

fn item_rating(tx: &Transaction<'_>, item_id: ItemId) -> Result<u8> {
    let rating: i64 = tx
        .query_row(
            "SELECT rating FROM items WHERE id = ?1",
            [item_id.0],
            |row| row.get(0),
        )
        .map_err(|e| PhoenixError::Storage(format!("read item rating: {e}")))?;
    u8::try_from(rating).map_err(|_| {
        PhoenixError::Storage(format!("item {} has invalid rating {rating}", item_id.0))
    })
}

fn item_content_rating(tx: &Transaction<'_>, item_id: ItemId) -> Result<ContentRating> {
    let raw: String = tx
        .query_row(
            "SELECT content_rating FROM items WHERE id = ?1",
            [item_id.0],
            |row| row.get(0),
        )
        .map_err(|e| PhoenixError::Storage(format!("read item content_rating: {e}")))?;
    ContentRating::from_canonical_str(&raw).ok_or_else(|| {
        PhoenixError::Storage(format!(
            "unknown content_rating `{}`",
            raw.to_ascii_lowercase()
        ))
    })
}

fn item_flag(tx: &Transaction<'_>, item_id: ItemId, column: &str) -> Result<bool> {
    let sql = format!("SELECT {column} FROM items WHERE id = ?1");
    let value: i64 = tx
        .query_row(&sql, [item_id.0], |row| row.get(0))
        .map_err(|e| PhoenixError::Storage(format!("read item {column}: {e}")))?;
    Ok(value != 0)
}

fn item_annotation(tx: &Transaction<'_>, item_id: ItemId) -> Result<Option<String>> {
    tx.query_row(
        "SELECT annotation FROM items WHERE id = ?1",
        [item_id.0],
        |row| row.get(0),
    )
    .map_err(|e| PhoenixError::Storage(format!("read item annotation: {e}")))
}

fn item_name(tx: &Transaction<'_>, item_id: ItemId) -> Result<String> {
    tx.query_row("SELECT name FROM items WHERE id = ?1", [item_id.0], |row| {
        row.get(0)
    })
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
}
