//! Desktop live-library support for Smart Auto-Filing rules: dry-run preview, transactional
//! apply through the shared op log (`apply_change_set` / `undo_change_set`), and locked-folder
//! topology inspection for desktop file-drop / folder imports.

use std::collections::{HashMap, HashSet};

use phoenix_core::auto_filing::{
    AUTO_FILING_ACTOR, AutoFilingRule, ItemInput, evaluate_rules, scan_requirements,
};
use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, FolderId, ItemId, MediaKind, PhoenixError,
    Provenance, TagId,
};
use rusqlite::OptionalExtension;

use super::{LiveLibrary, find_or_insert_tag_preserving_group, now_ms, storage_err};

/// One item matched by a desktop Smart Auto-Filing preview/apply scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFilingPreviewItem {
    pub item_id: ItemId,
    pub name: String,
    pub matched_rule_ids: Vec<String>,
    pub add_tags: Vec<String>,
    pub add_folders: Vec<(FolderId, String)>,
    pub set_star: Option<u8>,
    pub set_favourite: Option<bool>,
}

/// Summary of a desktop Smart Auto-Filing dry-run preview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoFilingPreviewReport {
    pub scanned_count: usize,
    pub skipped_locked_folders: usize,
    pub matches: Vec<AutoFilingPreviewItem>,
}

/// Summary of applying Smart Auto-Filing rules to the live desktop library.
#[derive(Debug, Clone, Default)]
pub struct AutoFilingApplyReport {
    pub matched_items: usize,
    pub applied_ops: usize,
    pub skipped_locked_folders: usize,
    pub change_set: Option<ChangeSet>,
}

/// Returns every password-protected folder and its descendants in `conn`, delegating to the
/// canonical folder-lock topology helper in `phoenix-db`.
pub(crate) fn locked_folder_ids_in_conn(
    conn: &rusqlite::Connection,
) -> phoenix_core::Result<HashSet<FolderId>> {
    phoenix_db::folders::all_protected_folder_ids_in_conn(conn)
}

/// Maps every unlocked folder's `eagle_id` (and numeric id fallback) to `(FolderId, display_key)`.
pub(crate) fn unlocked_folders_map_in_conn(
    conn: &rusqlite::Connection,
    locked: &HashSet<FolderId>,
) -> phoenix_core::Result<HashMap<String, (FolderId, String)>> {
    let mut stmt = conn
        .prepare_cached("SELECT id, eagle_id, name FROM folders")
        .map_err(storage_err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(storage_err)?;
    let mut map = HashMap::new();
    for row in rows {
        let (id, eagle_id, name) = row.map_err(storage_err)?;
        let fid = FolderId(id);
        if locked.contains(&fid) {
            continue;
        }
        let label = if name.trim().is_empty() {
            eagle_id.clone().unwrap_or_else(|| id.to_string())
        } else {
            name
        };
        if let Some(eid) = eagle_id {
            map.insert(eid, (fid, label.clone()));
        }
        map.insert(id.to_string(), (fid, label));
    }
    Ok(map)
}

impl LiveLibrary {
    /// Returns every password-protected folder and descendant directly from SQLite.
    pub fn locked_folder_ids(&self) -> phoenix_core::Result<HashSet<FolderId>> {
        let conn = self.aux_conn.lock().unwrap_or_else(|e| e.into_inner());
        locked_folder_ids_in_conn(&conn)
    }

    /// Validates an `AddToFolder` target directly against SQLite: verifies the folder exists,
    /// rejects any password-protected folder or descendant (failing closed on DB error), and
    /// returns the canonical Eagle ID (or numeric id string if the folder has no Eagle ID).
    pub fn validate_and_canonicalize_folder_target(
        &self,
        raw: &str,
    ) -> phoenix_core::Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(PhoenixError::InvalidInput(
                "target folder id must not be empty".into(),
            ));
        }
        let conn = self.aux_conn.lock().unwrap_or_else(|e| e.into_inner());
        let locked = locked_folder_ids_in_conn(&conn)?;
        let by_eagle: Option<(u32, Option<String>)> = conn
            .query_row(
                "SELECT id, eagle_id FROM folders WHERE eagle_id = ?1 LIMIT 1",
                [trimmed],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage_err)?;
        let resolved = if let Some(found) = by_eagle {
            Some(found)
        } else if let Ok(numeric_id) = trimmed.parse::<u32>() {
            conn.query_row(
                "SELECT id, eagle_id FROM folders WHERE id = ?1 LIMIT 1",
                [numeric_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage_err)?
        } else {
            None
        };
        let Some((id, eagle_id)) = resolved else {
            return Err(PhoenixError::InvalidInput(format!(
                "Target folder `{trimmed}` no longer exists."
            )));
        };
        if locked.contains(&FolderId(id)) {
            return Err(PhoenixError::Unauthorized(
                "Password-locked folders cannot be auto-filing targets.".into(),
            ));
        }
        Ok(eagle_id.unwrap_or_else(|| id.to_string()))
    }

    /// Dry-runs `rules` against all non-trashed unprotected items in the library.
    pub fn preview_auto_filing_rules(
        &self,
        rules: &[AutoFilingRule],
    ) -> phoenix_core::Result<AutoFilingPreviewReport> {
        let conn = self.aux_conn.lock().unwrap_or_else(|e| e.into_inner());
        let req = scan_requirements(rules);
        let locked_folders = locked_folder_ids_in_conn(&conn)?;

        if !req.has_active_rules {
            let scanned_count: usize = if locked_folders.is_empty() {
                conn.query_row(
                    "SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NULL",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(storage_err)?
                .max(0) as usize
            } else {
                let locked_json =
                    serde_json::to_string(&locked_folders.iter().map(|f| f.0).collect::<Vec<_>>())
                        .map_err(storage_err)?;
                conn.query_row(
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
                .map_err(storage_err)?
                .max(0) as usize
            };
            return Ok(AutoFilingPreviewReport {
                scanned_count,
                skipped_locked_folders: 0,
                matches: Vec::new(),
            });
        }

        let mut folder_by_key: HashMap<String, (FolderId, String)> = HashMap::new();
        if req.needs_folders() {
            let mut stmt = conn
                .prepare_cached("SELECT id, eagle_id, name FROM folders")
                .map_err(storage_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(storage_err)?;
            for row in rows {
                let (id, eagle_id, name) = row.map_err(storage_err)?;
                let fid = FolderId(id);
                let display = if name.trim().is_empty() {
                    eagle_id.clone().unwrap_or_else(|| id.to_string())
                } else {
                    name
                };
                if let Some(eid) = eagle_id {
                    folder_by_key.insert(eid, (fid, display.clone()));
                }
                folder_by_key.insert(id.to_string(), (fid, display));
            }
        }

        // Only scan `item_folders` for folder IDs actually referenced by locked-folder
        // exclusion or active `AddToFolder` actions, hitting `idx_item_folders_folder`.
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
            let folders_json = serde_json::to_string(&relevant_folder_ids).map_err(storage_err)?;
            let mut stmt = conn
                .prepare_cached(
                    "SELECT item_id, folder_id FROM item_folders
                     WHERE folder_id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(storage_err)?;
            let rows = stmt
                .query_map([folders_json], |row| {
                    Ok((row.get::<_, u32>(0)?, FolderId(row.get(1)?)))
                })
                .map_err(storage_err)?;
            for row in rows {
                let (item_id, fid) = row.map_err(storage_err)?;
                item_folders.entry(item_id).or_default().insert(fid);
            }
        }

        // Only scan `tags` and `item_tags` when active rules inspect or add tags, and filter
        // `item_tags` to referenced tag IDs via `idx_item_tags_tag`.
        let mut item_tags: HashMap<u32, Vec<String>> = HashMap::new();
        if req.needs_tags() {
            let mut matched_tag_names: HashMap<u32, String> = HashMap::new();
            {
                let mut stmt = conn
                    .prepare_cached("SELECT id, name FROM tags")
                    .map_err(storage_err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(storage_err)?;
                for row in rows {
                    let (tag_id, tag_name) = row.map_err(storage_err)?;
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
                        .map_err(storage_err)?;
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT item_id, tag_id FROM item_tags
                         WHERE suggested = 0
                           AND tag_id IN (SELECT value FROM json_each(?1))",
                    )
                    .map_err(storage_err)?;
                let rows = stmt
                    .query_map([tag_ids_json], |row| {
                        Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
                    })
                    .map_err(storage_err)?;
                for row in rows {
                    let (item_id, tag_id) = row.map_err(storage_err)?;
                    if let Some(tag_name) = matched_tag_names.get(&tag_id) {
                        item_tags.entry(item_id).or_default().push(tag_name.clone());
                    }
                }
            }
        }

        let mut scanned_count = 0usize;
        let mut skipped_locked_folders = 0usize;
        let mut matches = Vec::new();
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, name, ext, kind, width, height, url, rating, favourite
                     FROM items
                     WHERE trashed_at_ms IS NULL
                     ORDER BY id ASC",
                )
                .map_err(storage_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, u32>(4)?,
                        row.get::<_, u32>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, u8>(7)?,
                        row.get::<_, bool>(8)?,
                    ))
                })
                .map_err(storage_err)?;
            for row in rows {
                let (id, name, ext, kind_raw, width, height, url, rating, favourite) =
                    row.map_err(storage_err)?;
                let folders = item_folders.remove(&id).unwrap_or_default();
                if !locked_folders.is_empty()
                    && folders.iter().any(|fid| locked_folders.contains(fid))
                {
                    continue;
                }
                scanned_count += 1;
                let tags = item_tags.remove(&id).unwrap_or_default();
                let input = ItemInput {
                    name: name.clone(),
                    ext,
                    kind: MediaKind::from_str_or_other(&kind_raw),
                    width,
                    height,
                    url,
                    tags,
                    rating,
                    favourite,
                };
                let plan = evaluate_rules(rules, &input);
                if plan.matched_rule_ids.is_empty() {
                    continue;
                }
                let mut add_folders = Vec::new();
                for folder_key in &plan.add_folders {
                    let Some((fid, display)) = folder_by_key.get(folder_key) else {
                        continue;
                    };
                    if locked_folders.contains(fid) {
                        skipped_locked_folders += 1;
                        continue;
                    }
                    if !folders.contains(fid) && !add_folders.iter().any(|(f, _)| f == fid) {
                        add_folders.push((*fid, display.clone()));
                    }
                }
                let effective = !plan.add_tags.is_empty()
                    || !add_folders.is_empty()
                    || plan.set_star.is_some()
                    || plan.set_favourite.is_some();
                if !effective {
                    continue;
                }
                matches.push(AutoFilingPreviewItem {
                    item_id: ItemId(id),
                    name,
                    matched_rule_ids: plan.matched_rule_ids,
                    add_tags: plan.add_tags,
                    add_folders,
                    set_star: plan.set_star,
                    set_favourite: plan.set_favourite,
                });
            }
        }
        Ok(AutoFilingPreviewReport {
            scanned_count,
            skipped_locked_folders,
            matches,
        })
    }

    /// Applies `rules` transactionally via [`Self::apply_change_set`] with full `op_log` undo
    /// support, skipping password-protected folders and items.
    pub fn apply_auto_filing_rules(
        &self,
        rules: &[AutoFilingRule],
    ) -> phoenix_core::Result<AutoFilingApplyReport> {
        let preview = self.preview_auto_filing_rules(rules)?;
        if preview.matches.is_empty() {
            return Ok(AutoFilingApplyReport {
                matched_items: 0,
                applied_ops: 0,
                skipped_locked_folders: preview.skipped_locked_folders,
                change_set: None,
            });
        }

        // Ensure all required tags exist before constructing ChangeOps.
        let mut tag_ids: HashMap<String, TagId> = HashMap::new();
        {
            let mut needed: Vec<String> = Vec::new();
            for entry in &preview.matches {
                for tag in &entry.add_tags {
                    if !needed.contains(tag) {
                        needed.push(tag.clone());
                    }
                }
            }
            if !needed.is_empty() {
                let mut db = self.lock_writer_ready()?;
                let tx = db
                    .conn_mut()
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(storage_err)?;
                for tag in needed {
                    let tid = find_or_insert_tag_preserving_group(&tx, &tag)?;
                    tag_ids.insert(tag, tid);
                }
                tx.commit().map_err(storage_err)?;
            }
        }

        let stamp = now_ms();
        let mut ops: Vec<ChangeOp> = Vec::new();
        for entry in &preview.matches {
            for tag in &entry.add_tags {
                if let Some(&tag_id) = tag_ids.get(tag) {
                    ops.push(ChangeOp::AddTag {
                        item_id: entry.item_id,
                        tag_id,
                        suggested: false,
                        provenance: Provenance {
                            source: AUTO_FILING_ACTOR.to_string(),
                            updated_at_ms: stamp,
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
            return Ok(AutoFilingApplyReport {
                matched_items: 0,
                applied_ops: 0,
                skipped_locked_folders: preview.skipped_locked_folders,
                change_set: None,
            });
        }

        let initial_matched = preview.matches.len();
        let proposal = ChangeSet {
            id: ChangeSetId(0),
            summary: format!("Auto-filing rules ({initial_matched} items)"),
            actor: AUTO_FILING_ACTOR.to_string(),
            created_at_ms: stamp,
            state: ChangeSetState::Proposed,
            ops,
        };
        let mut toctou_skipped_locked = 0usize;
        let mut final_matched_items = 0usize;
        let applied =
            self.apply_change_set_with_actor_guarded(&proposal, AUTO_FILING_ACTOR, |db, ops| {
                filter_desktop_ops_against_locked_folders(
                    db.conn(),
                    ops,
                    &mut toctou_skipped_locked,
                )?;
                final_matched_items = ops
                    .iter()
                    .map(ChangeOp::item_id)
                    .collect::<HashSet<_>>()
                    .len();
                Ok(())
            })?;
        match applied {
            Some((recorded, outcome)) => Ok(AutoFilingApplyReport {
                matched_items: final_matched_items,
                applied_ops: outcome.count as usize,
                skipped_locked_folders: preview.skipped_locked_folders + toctou_skipped_locked,
                change_set: Some(recorded),
            }),
            None => Ok(AutoFilingApplyReport {
                matched_items: 0,
                applied_ops: 0,
                skipped_locked_folders: preview.skipped_locked_folders + toctou_skipped_locked,
                change_set: None,
            }),
        }
    }
}

/// Runs under the desktop writer DB lock immediately before `apply_and_stamp` to eliminate any
/// TOCTOU window between preview evaluation and commit: re-reads password-protected folders
/// directly from SQLite and strips any op targeting a locked folder or any item belonging to a
/// locked folder. Fails closed on any storage error.
pub(crate) fn filter_desktop_ops_against_locked_folders(
    conn: &rusqlite::Connection,
    ops: &mut Vec<ChangeOp>,
    skipped_locked_folders: &mut usize,
) -> phoenix_core::Result<()> {
    let locked = locked_folder_ids_in_conn(conn)?;
    if locked.is_empty() || ops.is_empty() {
        return Ok(());
    }
    let touched_items: Vec<ItemId> = ops.iter().map(ChangeOp::item_id).collect();
    let locked_vec: Vec<FolderId> = locked.iter().copied().collect();
    let locked_items =
        phoenix_db::folders::locked_item_ids_among_in_conn(conn, &touched_items, &locked_vec)?;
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
