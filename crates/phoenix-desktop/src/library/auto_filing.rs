//! Desktop live-library support for Smart Auto-Filing rules: dry-run preview, transactional
//! apply through the shared op log (`apply_change_set` / `undo_change_set`), and locked-folder
//! topology inspection for desktop file-drop / folder imports.

use std::collections::{HashMap, HashSet};

use phoenix_core::auto_filing::{AUTO_FILING_ACTOR, AutoFilingRule};
use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, FolderId, ItemId, PhoenixError, Provenance,
    TagId,
};
use rusqlite::OptionalExtension;

use super::{
    LiveLibrary, find_or_insert_tag_preserving_group, now_ms, open_read_only, storage_err,
};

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

impl From<phoenix_db::auto_filing::AutoFilingMatch> for AutoFilingPreviewItem {
    fn from(m: phoenix_db::auto_filing::AutoFilingMatch) -> Self {
        Self {
            item_id: m.item_id,
            name: m.name,
            matched_rule_ids: m.matched_rule_ids,
            add_tags: m.add_tags,
            add_folders: m
                .add_folders
                .into_iter()
                .map(|f| (f.folder_id, f.display_name))
                .collect(),
            set_star: m.set_star,
            set_favourite: m.set_favourite,
        }
    }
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
    ///
    /// Opens a dedicated read-only WAL connection so background auto-filing worker jobs
    /// never block foreground UI/detail reads on `self.aux_conn`.
    pub fn locked_folder_ids(&self) -> phoenix_core::Result<HashSet<FolderId>> {
        let conn = open_read_only(&self.db_path)?;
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

    /// Dry-runs `rules` against all non-trashed unprotected items in the library using the
    /// shared streaming SQLite scanner in `phoenix-db`.
    ///
    /// Opens a dedicated read-only WAL connection so foreground UI/detail reads on
    /// `self.aux_conn` are never blocked behind full-library scans.
    pub fn preview_auto_filing_rules(
        &self,
        rules: &[AutoFilingRule],
    ) -> phoenix_core::Result<AutoFilingPreviewReport> {
        let conn = open_read_only(&self.db_path)?;
        let mut matches = Vec::new();
        let stats = phoenix_db::auto_filing::stream_auto_filing_in_conn(&conn, rules, |item| {
            matches.push(AutoFilingPreviewItem::from(item));
        })?;
        Ok(AutoFilingPreviewReport {
            scanned_count: stats.scanned_count,
            skipped_locked_folders: stats.skipped_locked_folders,
            matches,
        })
    }

    /// Check the approved set against the current library before creating even a single tag.
    /// The scanner visits items in ID order, so checking the preview takes constant extra space.
    ///
    /// Opens a dedicated read-only WAL connection for the verification scan so foreground
    /// UI/detail reads on `self.aux_conn` are never blocked before the write transaction begins.
    pub fn apply_auto_filing_rules(
        &self,
        rules: &[AutoFilingRule],
        preview: &AutoFilingPreviewReport,
    ) -> phoenix_core::Result<AutoFilingApplyReport> {
        {
            let conn = open_read_only(&self.db_path)?;
            let mut approved = preview.matches.iter();
            let mut unchanged = true;
            let stats =
                phoenix_db::auto_filing::stream_auto_filing_in_conn(&conn, rules, |item| {
                    unchanged &= approved.next() == Some(&AutoFilingPreviewItem::from(item));
                })?;
            if !unchanged
                || approved.next().is_some()
                || stats.scanned_count != preview.scanned_count
                || stats.skipped_locked_folders != preview.skipped_locked_folders
            {
                return Err(PhoenixError::InvalidInput(
                    "The library changed. Preview the rules again before applying them.".into(),
                ));
            }
        }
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
/// TOCTOU window between preview evaluation and commit, delegating to the shared privacy filter in
/// `phoenix-db`.
pub(crate) fn filter_desktop_ops_against_locked_folders(
    conn: &rusqlite::Connection,
    ops: &mut Vec<ChangeOp>,
    skipped_locked_folders: &mut usize,
) -> phoenix_core::Result<()> {
    phoenix_db::auto_filing::filter_ops_against_locked_folders_in_conn(
        conn,
        ops,
        skipped_locked_folders,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use phoenix_core::auto_filing::{AutoFilingRule, MatchMode, RuleAction, RuleCondition};

    use super::super::tests::seeded_library;
    use super::*;

    fn sample_rule() -> Vec<AutoFilingRule> {
        vec![AutoFilingRule {
            id: "r-png-tag".into(),
            name: "Tag PNGs".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::ExtensionIn(vec!["png".into()])],
            actions: vec![RuleAction::AddTags {
                tags: vec!["auto-png".into()],
            }],
            stop_on_match: false,
        }]
    }

    #[test]
    fn preview_auto_filing_rules_never_locks_aux_conn() {
        let (lib, dir) = seeded_library("auto-filing-preview-no-aux-lock");
        let lib = Arc::new(lib);
        let rules = sample_rule();

        // Hold `aux_conn` for the entire duration of `preview_auto_filing_rules` on another thread.
        let _aux_guard = lib.aux_conn.lock().unwrap();
        let worker_lib = Arc::clone(&lib);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let report = worker_lib.preview_auto_filing_rules(&rules);
            let _ = tx.send(report);
        });
        let report = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("preview_auto_filing_rules must never deadlock on aux_conn")
            .expect("preview ok");
        assert_eq!(report.scanned_count, 7);
        assert_eq!(report.matches.len(), 2);
        handle.join().unwrap();
        drop(_aux_guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn apply_auto_filing_rules_never_locks_aux_conn() {
        let (lib, dir) = seeded_library("auto-filing-apply-no-aux-lock");
        let lib = Arc::new(lib);
        let rules = sample_rule();
        let preview = lib.preview_auto_filing_rules(&rules).expect("preview ok");
        assert_eq!(preview.matches.len(), 2);

        // Hold `aux_conn` for the entire duration of `apply_auto_filing_rules` on another thread.
        let _aux_guard = lib.aux_conn.lock().unwrap();
        let worker_lib = Arc::clone(&lib);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let applied = worker_lib.apply_auto_filing_rules(&rules, &preview);
            let _ = tx.send(applied);
        });
        let applied = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("apply_auto_filing_rules must never deadlock on aux_conn")
            .expect("apply ok");
        assert_eq!(applied.matched_items, 2);
        assert_eq!(applied.applied_ops, 2);
        assert!(applied.change_set.is_some());
        handle.join().unwrap();
        drop(_aux_guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn locked_folder_ids_never_locks_aux_conn() {
        let (lib, dir) = seeded_library("auto-filing-locked-folders-no-aux-lock");
        lib.exec_sql_for_test(
            r#"UPDATE folders SET eagle_extra_json = '{"password":"secret"}' WHERE id = 2;"#,
        );
        let lib = Arc::new(lib);

        let _aux_guard = lib.aux_conn.lock().unwrap();
        let worker_lib = Arc::clone(&lib);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let locked = worker_lib.locked_folder_ids();
            let _ = tx.send(locked);
        });
        let locked = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("locked_folder_ids must never deadlock on aux_conn")
            .expect("locked_folder_ids ok");
        assert!(locked.contains(&FolderId(2)));
        assert!(locked.contains(&FolderId(3)));
        assert!(!locked.contains(&FolderId(1)));
        handle.join().unwrap();
        drop(_aux_guard);
        let _ = std::fs::remove_dir_all(dir);
    }
}
