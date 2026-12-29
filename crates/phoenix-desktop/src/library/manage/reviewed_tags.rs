//! One reviewed page is one SQLite transaction and one undo entry. Never
//! promote an existing suggestion or replace a more recent edit on undo.
use super::{LiveLibrary, bump_items_modified, now_ms, rebuild_tags_text, storage_err};
use phoenix_core::{ItemId, Result, TagId};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Assignment {
    pub item: ItemId,
    pub name: String,
    pub confidence_bps: Option<u16>,
    /// Set when the row was saved. Subsequent Undo/Redo target that exact tag.
    pub tag: Option<TagId>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewedTags {
    pub suggested: bool,
    pub stamp: i64,
    /// The provenance written to `item_tags.source` (kept as text so the step can be saved in
    /// the undo journal and read back after a restart).
    pub source: std::borrow::Cow<'static, str>,
    pub entries: Vec<Assignment>,
    /// Vocabulary rows created by this page, or actually removed by its Undo.
    pub vocabulary: HashMap<TagId, String>,
}

// Match the oldest case-insensitive name, as for a manual tag. A page can
// contain hundreds of distinct names; avoid one full vocabulary scan per chip.
fn existing_tags(
    tx: &rusqlite::Transaction<'_>,
    batch: &ReviewedTags,
) -> Result<HashMap<String, TagId>> {
    let names: HashSet<_> = batch
        .entries
        .iter()
        .map(|entry| entry.name.trim().to_ascii_lowercase())
        .collect();
    let names: Vec<_> = names.into_iter().collect();
    let mut known = HashMap::new();
    for chunk in names.chunks(super::IN_CHUNK) {
        let sql = format!(
            "SELECT MIN(id), name FROM tags WHERE name COLLATE NOCASE IN ({}) GROUP BY name COLLATE NOCASE",
            super::placeholders(chunk.len())
        );
        let mut stmt = tx.prepare(&sql).map_err(storage_err)?;
        let mut rows = stmt
            .query(rusqlite::params_from_iter(chunk))
            .map_err(storage_err)?;
        while let Some(row) = rows.next().map_err(storage_err)? {
            let id = row.get::<_, u32>(0).map_err(storage_err)?;
            let name = row.get::<_, String>(1).map_err(storage_err)?;
            known.insert(name.to_ascii_lowercase(), TagId(id));
        }
    }
    Ok(known)
}

impl LiveLibrary {
    /// Read just enough for a review card, without decoding media or palettes.
    pub fn review_target(&self, item: ItemId) -> Result<Option<(String, HashSet<String>)>> {
        let db = self.aux();
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT i.name, i.ext, t.name FROM items i
             LEFT JOIN item_tags it ON i.id = it.item_id LEFT JOIN tags t ON it.tag_id = t.id
             WHERE i.id = ?1 AND i.trashed_at_ms IS NULL",
            )
            .map_err(storage_err)?;
        let mut rows = stmt.query([item.0]).map_err(storage_err)?;
        let mut name = None;
        let mut tags = HashSet::new();
        while let Some(row) = rows.next().map_err(storage_err)? {
            if name.is_none() {
                let title: String = row.get(0).map_err(storage_err)?;
                let ext: String = row.get(1).map_err(storage_err)?;
                name = Some(if ext.is_empty() {
                    title
                } else {
                    format!("{title}.{ext}")
                });
            }
            if let Some(tag) = row.get::<_, Option<String>>(2).map_err(storage_err)? {
                tags.insert(tag.to_ascii_lowercase());
            }
        }
        Ok(name.map(|name| (name, tags)))
    }

    pub fn apply_reviewed_tags(&self, batch: &ReviewedTags, add: bool) -> Result<ReviewedTags> {
        let mut changed = ReviewedTags {
            suggested: batch.suggested,
            stamp: batch.stamp,
            source: batch.source.clone(),
            entries: Vec::new(),
            vocabulary: HashMap::new(),
        };
        let mut items = HashSet::new();
        let (pre, stamp) = {
            let mut db = self.lock_writer_ready()?;
            let (tx, pre) = self.begin_write(db.conn_mut())?;
            {
                let mut names = if add {
                    existing_tags(&tx, batch)?
                } else {
                    HashMap::new()
                };
                let sql = if add {
                    "INSERT INTO item_tags(item_id,tag_id,suggested,source,updated_at_ms,confidence_bps)
                     SELECT id, ?2, ?3, ?4, ?5, ?6 FROM items
                     WHERE id=?1 AND trashed_at_ms IS NULL
                         AND EXISTS(SELECT 1 FROM tags WHERE id=?2 AND name=?7 COLLATE NOCASE)
                     ON CONFLICT(item_id,tag_id) DO NOTHING"
                } else {
                    "DELETE FROM item_tags WHERE item_id=?1 AND tag_id=?2 AND suggested=?3
                       AND source=?4 AND updated_at_ms=?5 AND confidence_bps IS ?6
                       AND EXISTS(SELECT 1 FROM tags WHERE id=?2 AND name=?7 COLLATE NOCASE)"
                };
                let mut write = tx.prepare(sql).map_err(storage_err)?;
                let mut active = tx
                    .prepare("SELECT 1 FROM items WHERE id=?1 AND trashed_at_ms IS NULL")
                    .map_err(storage_err)?;
                let mut checked = HashSet::new();
                for entry in &batch.entries {
                    let name = entry.name.trim();
                    if name.is_empty() {
                        continue;
                    }
                    if add && !checked.contains(&entry.item) {
                        if !active.exists([entry.item.0]).map_err(storage_err)? {
                            continue;
                        }
                        checked.insert(entry.item);
                    }
                    let tag = if add {
                        let key = name.to_ascii_lowercase();
                        if let Some(&tag) = names.get(&key) {
                            // A pre-existing tag might have been renamed or replaced since Undo.
                            if entry.tag.is_some_and(|id| id != tag) {
                                continue;
                            }
                            tag
                        } else {
                            // Redo may recreate only a vocabulary row this review created.
                            if let Some(id) = entry.tag
                                && batch.vocabulary.get(&id).map(String::as_str) != Some(name)
                            {
                                continue;
                            }
                            if tx.execute("INSERT INTO tags(id,name) VALUES (?1,?2) ON CONFLICT DO NOTHING",
                                params![entry.tag.map(|id| id.0),name]).map_err(storage_err)? == 0 {
                                continue;
                            }
                            let tag =
                                TagId(tx.last_insert_rowid().try_into().map_err(storage_err)?);
                            names.insert(key, tag);
                            changed.vocabulary.insert(tag, name.to_owned());
                            tag
                        }
                    } else if let Some(tag) = entry.tag {
                        tag
                    } else {
                        continue;
                    };
                    let count = write
                        .execute(params![
                            entry.item.0,
                            tag.0,
                            batch.suggested,
                            batch.source.as_ref(),
                            batch.stamp,
                            entry.confidence_bps,
                            name,
                        ])
                        .map_err(storage_err)?;
                    if count > 0 {
                        items.insert(entry.item);
                        changed.entries.push(Assignment {
                            tag: Some(tag),
                            ..entry.clone()
                        });
                    }
                }
            }
            if items.is_empty() {
                return Ok(changed);
            }
            if !add && !batch.vocabulary.is_empty() {
                let mut check = tx
                    .prepare(
                        "SELECT parent_id FROM tags WHERE id=?1 AND name=?2 AND group_id IS NULL
                        AND NOT EXISTS(SELECT 1 FROM item_tags WHERE tag_id=?1)",
                    )
                    .map_err(storage_err)?;
                let mut promote = tx
                    .prepare("UPDATE tags SET parent_id=?1 WHERE parent_id=?2")
                    .map_err(storage_err)?;
                let mut remove = tx
                    .prepare("DELETE FROM tags WHERE id=?1")
                    .map_err(storage_err)?;
                let removed: HashSet<_> = changed.entries.iter().filter_map(|a| a.tag).collect();
                for (&id, name) in &batch.vocabulary {
                    if !removed.contains(&id) {
                        continue;
                    }
                    let deletable_parent: Option<Option<u32>> = check
                        .query_row(params![id.0, name], |r| r.get(0))
                        .optional()
                        .map_err(storage_err)?;
                    if let Some(parent_id) = deletable_parent {
                        // Promote direct children to the deleted tag's former parent so the DB
                        // matches `FastCatalog::delete_tag` and never orphans a subtree.
                        let safe_parent = parent_id.filter(|&p| p != id.0);
                        promote
                            .execute(params![safe_parent, id.0])
                            .map_err(storage_err)?;
                        if remove.execute(params![id.0]).map_err(storage_err)? != 0 {
                            changed.vocabulary.insert(id, name.clone());
                        }
                    }
                }
            }
            let ids: Vec<_> = items.iter().copied().collect();
            let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
            bump_items_modified(&tx, &ids, stamp)?;
            rebuild_tags_text(
                &tx,
                &ids.iter().map(|id| i64::from(id.0)).collect::<Vec<_>>(),
            )?;
            tx.commit().map_err(storage_err)?;
            (pre, stamp)
        };
        self.with_catalog_mut(pre, |cat| {
            if add {
                let mut seen = HashSet::new();
                for entry in &changed.entries {
                    let Some(tag) = entry.tag else { continue };
                    if seen.insert(tag) {
                        cat.upsert_tag_name(tag, &entry.name);
                    }
                    if batch.suggested {
                        cat.add_suggestion(entry.item, tag);
                    } else {
                        cat.add_tag(&[entry.item], tag);
                    }
                }
            } else {
                cat.remove_assignments(
                    changed
                        .entries
                        .iter()
                        .filter_map(|a| Some((a.item, a.tag?))),
                );
                if !changed.vocabulary.is_empty() {
                    for &tag in changed.vocabulary.keys() {
                        cat.delete_tag(tag, &[]);
                    }
                }
            }
            cat.touch_modified(&items.into_iter().collect::<Vec<_>>(), stamp);
        });
        Ok(changed)
    }
}
