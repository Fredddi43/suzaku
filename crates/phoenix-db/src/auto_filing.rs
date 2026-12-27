//! Shared streaming SQLite Smart Auto-Filing scanner and locked-folder privacy filter used by
//! both `phoenix-desktop` and `phoenixd`.
//!
//! Design guarantees:
//! - Streams `items` rows in deterministic `id ASC` order without buffering the full library in
//!   memory, progressively removing per-item tag/folder lookup entries as each row is evaluated.
//! - Skips `folders`, `item_folders`, `tags`, and `item_tags` scans whenever active rules do not
//!   reference them, and filters join scans to only relevant folder/tag IDs.
//! - Enforces strict password-locked folder privacy (ignoring any session unlocks): items in any
//!   password-protected folder or descendant are never scanned or mutated, and `AddToFolder`
//!   actions targeting locked folders are skipped and counted.

use std::collections::{HashMap, HashSet};

use phoenix_core::auto_filing::{
    AutoFilingRule, AutoFilingScratch, CompiledRuleset, ItemInput, scan_requirements,
};
use phoenix_core::{ChangeOp, FolderId, ItemId, MediaKind, PhoenixError, Result};
use rusqlite::Connection;

use crate::folders::{all_protected_folder_ids_in_conn, locked_item_ids_among_in_conn};

/// Resolved folder target for an `AddToFolder` filing action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFilingFolderTarget {
    pub folder_id: FolderId,
    /// Canonical Eagle ID when present, falling back to the numeric folder ID string.
    pub canonical_id: String,
    /// Human-readable folder name (falling back to `canonical_id` if blank).
    pub display_name: String,
}

/// Effective filing changes matched for one unprotected library item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFilingMatch {
    pub item_id: ItemId,
    pub eagle_id: String,
    pub name: String,
    pub matched_rule_ids: Vec<String>,
    pub add_tags: Vec<String>,
    pub add_folders: Vec<AutoFilingFolderTarget>,
    pub set_star: Option<u8>,
    pub set_favourite: Option<bool>,
}

/// Summary counters returned by [`stream_auto_filing_in_conn`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutoFilingScanStats {
    pub scanned_count: usize,
    pub matched_count: usize,
    pub skipped_locked_folders: usize,
}

/// Full collected result of [`scan_auto_filing_in_conn`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoFilingScanReport {
    pub scanned_count: usize,
    pub skipped_locked_folders: usize,
    pub matches: Vec<AutoFilingMatch>,
}

fn storage_err(context: &str) -> impl FnOnce(rusqlite::Error) -> PhoenixError + '_ {
    move |err| PhoenixError::Storage(format!("{context}: {err}"))
}

/// Streams all non-trashed, unprotected items in `conn`, evaluates `rules` row-by-row with zero
/// full-library `Vec` buffering, and invokes `on_match` for every item that has at least one
/// effective metadata change.
pub fn stream_auto_filing_in_conn<F>(
    conn: &Connection,
    rules: &[AutoFilingRule],
    mut on_match: F,
) -> Result<AutoFilingScanStats>
where
    F: FnMut(AutoFilingMatch),
{
    let req = scan_requirements(rules);
    let locked_folders = all_protected_folder_ids_in_conn(conn)?;

    if !req.has_active_rules {
        let scanned_count: usize = if locked_folders.is_empty() {
            conn.query_row(
                "SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NULL",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(storage_err("count active items for auto-filing"))?
            .max(0) as usize
        } else {
            let locked_json =
                serde_json::to_string(&locked_folders.iter().map(|f| f.0).collect::<Vec<_>>())
                    .map_err(|e| {
                        PhoenixError::Storage(format!("serialize locked folder ids: {e}"))
                    })?;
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
            .map_err(storage_err("count unprotected items for auto-filing"))?
            .max(0) as usize
        };
        return Ok(AutoFilingScanStats {
            scanned_count,
            matched_count: 0,
            skipped_locked_folders: 0,
        });
    }

    // Only scan `folders` when at least one active rule has an `AddToFolder` action.
    let mut folder_by_key: HashMap<String, AutoFilingFolderTarget> = HashMap::new();
    if req.needs_folders() {
        let mut stmt = conn
            .prepare_cached("SELECT id, eagle_id, name FROM folders")
            .map_err(storage_err("prepare folders scan for auto-filing"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(storage_err("scan folders for auto-filing"))?;
        for row in rows {
            let (id, eagle_id, name) =
                row.map_err(storage_err("read folder row for auto-filing"))?;
            let fid = FolderId(id);
            let canonical_id = eagle_id.clone().unwrap_or_else(|| id.to_string());
            let display_name = if name.trim().is_empty() {
                canonical_id.clone()
            } else {
                name
            };
            let target = AutoFilingFolderTarget {
                folder_id: fid,
                canonical_id,
                display_name,
            };
            if let Some(eid) = eagle_id {
                folder_by_key.insert(eid, target.clone());
            }
            folder_by_key.insert(id.to_string(), target);
        }
    }

    // Only scan `item_folders` for folder IDs referenced by locked-folder exclusion or active
    // `AddToFolder` actions, hitting `idx_item_folders_folder`.
    let mut relevant_folder_ids: Vec<u32> = locked_folders.iter().map(|f| f.0).collect();
    if req.needs_folders() {
        for key in &req.referenced_folder_keys {
            if let Some(target) = folder_by_key.get(key)
                && !relevant_folder_ids.contains(&target.folder_id.0)
            {
                relevant_folder_ids.push(target.folder_id.0);
            }
        }
    }
    let mut item_folders: HashMap<u32, HashSet<FolderId>> = HashMap::new();
    if !relevant_folder_ids.is_empty() {
        let folders_json = serde_json::to_string(&relevant_folder_ids)
            .map_err(|e| PhoenixError::Storage(format!("serialize relevant folder ids: {e}")))?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT item_id, folder_id FROM item_folders
                 WHERE folder_id IN (SELECT value FROM json_each(?1))",
            )
            .map_err(storage_err("prepare item_folders scan for auto-filing"))?;
        let rows = stmt
            .query_map([folders_json], |row| {
                Ok((row.get::<_, u32>(0)?, FolderId(row.get(1)?)))
            })
            .map_err(storage_err("scan item_folders for auto-filing"))?;
        for row in rows {
            let (item_id, fid) =
                row.map_err(storage_err("read item_folders row for auto-filing"))?;
            item_folders.entry(item_id).or_default().insert(fid);
        }
    }

    // Only scan `tags` and `item_tags` when active rules inspect or add tags, filtering
    // `item_tags` to referenced tag IDs via `idx_item_tags_tag`.
    let mut item_tags: HashMap<u32, Vec<String>> = HashMap::new();
    if req.needs_tags() {
        let mut matched_tag_names: HashMap<u32, String> = HashMap::new();
        {
            let mut stmt = conn
                .prepare_cached("SELECT id, name FROM tags")
                .map_err(storage_err("prepare tags scan for auto-filing"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(storage_err("scan tags for auto-filing"))?;
            for row in rows {
                let (tag_id, tag_name) =
                    row.map_err(storage_err("read tag row for auto-filing"))?;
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
                    .map_err(|e| PhoenixError::Storage(format!("serialize tag ids: {e}")))?;
            let mut stmt = conn
                .prepare_cached(
                    "SELECT item_id, tag_id FROM item_tags
                     WHERE suggested = 0
                       AND tag_id IN (SELECT value FROM json_each(?1))",
                )
                .map_err(storage_err("prepare item_tags scan for auto-filing"))?;
            let rows = stmt
                .query_map([tag_ids_json], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
                })
                .map_err(storage_err("scan item_tags for auto-filing"))?;
            for row in rows {
                let (item_id, tag_id) =
                    row.map_err(storage_err("read item_tags row for auto-filing"))?;
                if let Some(tag_name) = matched_tag_names.get(&tag_id) {
                    item_tags.entry(item_id).or_default().push(tag_name.clone());
                }
            }
        }
    }

    let compiled_rules = CompiledRuleset::compile(rules);
    let mut scratch = AutoFilingScratch::default();
    let mut stats = AutoFilingScanStats::default();
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, eagle_id, name, ext, kind, width, height, url, rating, favourite
             FROM items
             WHERE trashed_at_ms IS NULL
             ORDER BY id ASC",
        )
        .map_err(storage_err("prepare items scan for auto-filing"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, u32>(5)?,
                row.get::<_, u32>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, u8>(8)?,
                row.get::<_, bool>(9)?,
            ))
        })
        .map_err(storage_err("scan items for auto-filing"))?;

    for row in rows {
        let (id, eagle_id, name, ext, kind_raw, width, height, url, rating, favourite) =
            row.map_err(storage_err("read item row for auto-filing"))?;
        let folders = item_folders.remove(&id).unwrap_or_default();
        if !locked_folders.is_empty() && folders.iter().any(|fid| locked_folders.contains(fid)) {
            continue;
        }
        stats.scanned_count += 1;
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
        let plan = compiled_rules.evaluate_with_scratch(&input, &mut scratch);
        if plan.matched_rule_ids.is_empty() {
            continue;
        }
        let mut add_folders: Vec<AutoFilingFolderTarget> = Vec::new();
        for folder_key in &plan.add_folders {
            let Some(target) = folder_by_key.get(folder_key) else {
                continue;
            };
            if locked_folders.contains(&target.folder_id) {
                stats.skipped_locked_folders += 1;
                continue;
            }
            if !folders.contains(&target.folder_id)
                && !add_folders.iter().any(|f| f.folder_id == target.folder_id)
            {
                add_folders.push(target.clone());
            }
        }
        let has_effective_change = !plan.add_tags.is_empty()
            || !add_folders.is_empty()
            || plan.set_star.is_some()
            || plan.set_favourite.is_some();
        if !has_effective_change {
            continue;
        }
        stats.matched_count += 1;
        on_match(AutoFilingMatch {
            item_id: ItemId(id),
            eagle_id,
            name,
            matched_rule_ids: plan.matched_rule_ids,
            add_tags: plan.add_tags,
            add_folders,
            set_star: plan.set_star,
            set_favourite: plan.set_favourite,
        });
    }

    Ok(stats)
}

/// Streams and collects all effective Smart Auto-Filing matches in `conn`.
pub fn scan_auto_filing_in_conn(
    conn: &Connection,
    rules: &[AutoFilingRule],
) -> Result<AutoFilingScanReport> {
    let mut matches = Vec::new();
    let stats = stream_auto_filing_in_conn(conn, rules, |item| matches.push(item))?;
    Ok(AutoFilingScanReport {
        scanned_count: stats.scanned_count,
        skipped_locked_folders: stats.skipped_locked_folders,
        matches,
    })
}

/// Runs under the writer DB lock immediately before committing a ChangeSet to eliminate any
/// TOCTOU window between evaluation and commit: re-reads password-protected folders directly
/// from SQLite (ignoring session unlocks) and strips any op targeting a locked folder or any
/// item belonging to a locked folder. Fails closed on any storage error.
pub fn filter_ops_against_locked_folders_in_conn(
    conn: &Connection,
    ops: &mut Vec<ChangeOp>,
    skipped_locked_folders: &mut usize,
) -> Result<()> {
    let locked = all_protected_folder_ids_in_conn(conn)?;
    if locked.is_empty() || ops.is_empty() {
        return Ok(());
    }
    let touched_items: Vec<ItemId> = ops.iter().map(ChangeOp::item_id).collect();
    let locked_vec: Vec<FolderId> = locked.iter().copied().collect();
    let locked_items = locked_item_ids_among_in_conn(conn, &touched_items, &locked_vec)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;
    use phoenix_core::auto_filing::{MatchMode, RuleAction, RuleCondition};

    fn insert_folder(
        db: &PhoenixDb,
        id: u32,
        eagle_id: &str,
        parent_id: Option<u32>,
        name: &str,
        password_verifier: Option<&str>,
    ) {
        let extra = password_verifier
            .map(|v| serde_json::json!({ "password": v }).to_string())
            .unwrap_or_else(|| "{}".to_string());
        db.conn()
            .execute(
                "INSERT INTO folders (id, eagle_id, parent_id, name, description, tags_json, modified_at_ms, sort_order, pinned, eagle_extra_json)
                 VALUES (?1, ?2, ?3, ?4, '', '[]', 1000, 0, 0, ?5)",
                rusqlite::params![id, eagle_id, parent_id, name, extra],
            )
            .unwrap();
    }

    fn insert_item(
        db: &PhoenixDb,
        id: u32,
        eagle_id: &str,
        name: &str,
        ext: &str,
        url: Option<&str>,
        trashed_at_ms: Option<i64>,
    ) {
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, url, rating, favourite, seen, created_at_ms, modified_at_ms, trashed_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'image', 1024, 1920, 1080, ?5, 0, 0, 1, 1000, 1000, ?6)",
                rusqlite::params![id, eagle_id, name, ext, url, trashed_at_ms],
            )
            .unwrap();
    }

    fn link_item_folder(db: &PhoenixDb, item_id: u32, folder_id: u32) {
        db.conn()
            .execute(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, 0)",
                rusqlite::params![item_id, folder_id],
            )
            .unwrap();
    }

    #[test]
    fn shared_streaming_scanner_enforces_locked_folder_privacy_and_rule_parity() {
        let db = PhoenixDb::open_in_memory().unwrap();

        insert_folder(&db, 1, "FOLD_OPEN", None, "Public Art", None);
        insert_folder(
            &db,
            2,
            "FOLD_LOCKED",
            None,
            "Private Vault",
            Some("$argon2id$v=19$m=19456,t=2,p=1$fake$hash"),
        );
        insert_folder(&db, 3, "FOLD_LOCKED_CHILD", Some(2), "Nested Secret", None);

        // 1: public item matching rule
        insert_item(
            &db,
            10,
            "ITEM_PUBLIC",
            "pixiv_sketch",
            "png",
            Some("https://www.pixiv.net/artworks/1"),
            None,
        );
        // 2: item directly in locked folder (must be excluded completely)
        insert_item(
            &db,
            11,
            "ITEM_IN_LOCKED",
            "pixiv_secret",
            "png",
            Some("https://www.pixiv.net/artworks/2"),
            None,
        );
        link_item_folder(&db, 11, 2);
        // 3: item in descendant of locked folder (must be excluded completely)
        insert_item(
            &db,
            12,
            "ITEM_IN_LOCKED_CHILD",
            "pixiv_nested_secret",
            "png",
            Some("https://www.pixiv.net/artworks/3"),
            None,
        );
        link_item_folder(&db, 12, 3);
        // 4: trashed item (must be excluded)
        insert_item(
            &db,
            13,
            "ITEM_TRASHED",
            "pixiv_trash",
            "png",
            Some("https://www.pixiv.net/artworks/4"),
            Some(2000),
        );
        // 5: non-matching public item
        insert_item(
            &db,
            14,
            "ITEM_OTHER",
            "unrelated",
            "jpg",
            Some("https://example.com/photo"),
            None,
        );

        let rules = vec![AutoFilingRule {
            id: "r1".to_string(),
            name: "Pixiv Art".to_string(),
            enabled: true,
            priority: 10,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::DomainContains("pixiv.net".to_string())],
            actions: vec![
                RuleAction::AddTags {
                    tags: vec!["pixiv".to_string()],
                },
                RuleAction::AddToFolder {
                    folder_id: "FOLD_OPEN".to_string(),
                },
                RuleAction::AddToFolder {
                    folder_id: "FOLD_LOCKED_CHILD".to_string(),
                },
                RuleAction::SetStar {
                    star: 5,
                    only_if_unrated: true,
                },
            ],
            stop_on_match: false,
        }];

        let report = scan_auto_filing_in_conn(db.conn(), &rules).unwrap();
        assert_eq!(
            report.scanned_count, 2,
            "only the 2 unprotected non-trashed items may be scanned"
        );
        assert_eq!(
            report.skipped_locked_folders, 1,
            "targeting a descendant of a locked folder must be skipped and counted"
        );
        assert_eq!(report.matches.len(), 1);
        let m = &report.matches[0];
        assert_eq!(m.item_id, ItemId(10));
        assert_eq!(m.eagle_id, "ITEM_PUBLIC");
        assert_eq!(m.add_tags, vec!["pixiv"]);
        assert_eq!(m.add_folders.len(), 1);
        assert_eq!(m.add_folders[0].folder_id, FolderId(1));
        assert_eq!(m.add_folders[0].canonical_id, "FOLD_OPEN");
        assert_eq!(m.add_folders[0].display_name, "Public Art");
        assert_eq!(m.set_star, Some(5));

        // Verify streaming callback reports identical stats and respects bounded sample capture.
        let mut streamed_ids = Vec::new();
        let stats = stream_auto_filing_in_conn(db.conn(), &rules, |item| {
            streamed_ids.push(item.item_id);
        })
        .unwrap();
        assert_eq!(stats.scanned_count, 2);
        assert_eq!(stats.matched_count, 1);
        assert_eq!(stats.skipped_locked_folders, 1);
        assert_eq!(streamed_ids, vec![ItemId(10)]);

        // Verify inactive rules fast-path also excludes locked items from scanned_count.
        let stats_empty = stream_auto_filing_in_conn(db.conn(), &[], |_| {}).unwrap();
        assert_eq!(stats_empty.scanned_count, 2);
        assert_eq!(stats_empty.matched_count, 0);

        // Verify TOCTOU op filter strips both ops on locked items and AddToFolder targeting locked folders.
        let mut ops = vec![
            ChangeOp::SetFavourite {
                item_id: ItemId(10),
                favourite: true,
            },
            ChangeOp::SetFavourite {
                item_id: ItemId(12),
                favourite: true,
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(10),
                folder_id: FolderId(3),
            },
            ChangeOp::AddToFolder {
                item_id: ItemId(10),
                folder_id: FolderId(1),
            },
        ];
        let mut skipped = 0;
        filter_ops_against_locked_folders_in_conn(db.conn(), &mut ops, &mut skipped).unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(ops.len(), 2);
        assert!(ops.iter().all(|op| op.item_id() == ItemId(10)));
    }
}
