//! What Undo / Redo needs from the library for the structural edits (tag rename / merge /
//! delete, folder move / delete, an import): snapshots of what a delete removes, the writes that
//! put it back, and [`LiveLibrary::undo_conflict`], the check that a step recorded earlier (maybe
//! before a restart) still fits the library before it runs.

use std::collections::{BTreeMap, HashSet};

use phoenix_core::{FolderId, ItemId, TagId};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{
    IN_CHUNK, LiveLibrary, bump_items_modified, now_ms, placeholders, read_folder_colors,
    rebuild_tags_text, storage_err, tag_exists, write_folder_colors,
};
use crate::undo::{Edit, StepCheck};

/// Most item rows one snapshot keeps (memberships of deleted folders, assignments of a deleted
/// tag). A bigger delete is not undoable, like any other edit past [`crate::ops::UNDO_MAX_ITEMS`].
pub(super) const SNAPSHOT_CAP: usize = crate::ops::UNDO_MAX_ITEMS;

/// Everything about a folder a delete removes, so Undo can put it back as it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSnapshot {
    pub id: FolderId,
    pub eagle_id: Option<String>,
    pub parent: Option<FolderId>,
    pub name: String,
    pub description: Option<String>,
    pub tags_json: String,
    pub sort_order: i64,
    pub cover_item: Option<ItemId>,
    pub pinned: bool,
    pub eagle_extra_json: Option<String>,
    /// The icon colour (`#RRGGBB`), kept outside the `folders` table.
    pub color: Option<String>,
    /// `(item, position)` of every item filed in the folder.
    pub members: Vec<(ItemId, i64)>,
}

/// One `item_tags` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagAssignmentRow {
    pub item: ItemId,
    pub suggested: bool,
    pub source: String,
    pub updated_at_ms: i64,
    pub confidence_bps: Option<i64>,
}

/// A tag and every assignment of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSnapshot {
    pub id: TagId,
    pub name: String,
    pub group_id: Option<i64>,
    #[serde(default)]
    pub parent_id: Option<TagId>,
    /// Direct child tags that were promoted when this tag was deleted or merged.
    #[serde(default)]
    pub promoted_children: Vec<TagId>,
    pub assignments: Vec<TagAssignmentRow>,
}

/// What a tag merge changed, so it can be taken back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagUnmerge {
    /// The merged-away tag as it was.
    pub from: TagSnapshot,
    /// The target's assignments, before the merge, on items that carried both tags.
    pub into_before: Vec<TagAssignmentRow>,
    /// Items that carried only the merged-away tag (the merge gave them the target).
    pub into_added: Vec<ItemId>,
}

// ── Reading snapshots (inside the caller's transaction) ───────────────────────────────────

/// Snapshots of the folders `ids`, or `None` when they hold more than [`SNAPSHOT_CAP`]
/// memberships between them (too large to undo).
pub(super) fn snapshot_folders(
    conn: &rusqlite::Connection,
    ids: &[u32],
) -> phoenix_core::Result<Option<Vec<FolderSnapshot>>> {
    let colors = read_folder_colors(conn);
    let mut out = Vec::with_capacity(ids.len());
    let mut members_total = 0usize;
    for id in ids {
        let row = conn
            .query_row(
                "SELECT eagle_id, parent_id, name, description, tags_json, sort_order,
                        cover_item_id, pinned, eagle_extra_json
                 FROM folders WHERE id = ?1",
                [id],
                |r| {
                    Ok(FolderSnapshot {
                        id: FolderId(*id),
                        eagle_id: r.get(0)?,
                        parent: r.get::<_, Option<u32>>(1)?.map(FolderId),
                        name: r.get(2)?,
                        description: r.get(3)?,
                        tags_json: r.get(4)?,
                        sort_order: r.get(5)?,
                        cover_item: r.get::<_, Option<u32>>(6)?.map(ItemId),
                        pinned: r.get::<_, i64>(7)? != 0,
                        eagle_extra_json: r.get(8)?,
                        color: None,
                        members: Vec::new(),
                    })
                },
            )
            .optional()
            .map_err(storage_err)?;
        let Some(mut snap) = row else {
            continue;
        };
        snap.color = colors.get(&id.to_string()).cloned();
        let room = SNAPSHOT_CAP.saturating_sub(members_total);
        let mut stmt = conn
            .prepare_cached(
                "SELECT item_id, position FROM item_folders WHERE folder_id = ?1
                 ORDER BY position, item_id LIMIT ?2",
            )
            .map_err(storage_err)?;
        snap.members = stmt
            .query_map(params![id, room as i64 + 1], |r| {
                Ok((ItemId(r.get(0)?), r.get(1)?))
            })
            .map_err(storage_err)?
            .collect::<Result<_, _>>()
            .map_err(storage_err)?;
        if snap.members.len() > room {
            return Ok(None);
        }
        members_total += snap.members.len();
        out.push(snap);
    }
    Ok(Some(out))
}

/// `tag`'s assignments restricted to `only` (every one when `None`); `None` past `cap` rows.
fn tag_rows(
    conn: &rusqlite::Connection,
    tag: TagId,
    cap: usize,
) -> phoenix_core::Result<Option<Vec<TagAssignmentRow>>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT item_id, suggested, source, updated_at_ms, confidence_bps
             FROM item_tags WHERE tag_id = ?1 ORDER BY item_id LIMIT ?2",
        )
        .map_err(storage_err)?;
    let rows: Vec<TagAssignmentRow> = stmt
        .query_map(params![tag.0, cap as i64 + 1], read_assignment)
        .map_err(storage_err)?
        .collect::<Result<_, _>>()
        .map_err(storage_err)?;
    Ok((rows.len() <= cap).then_some(rows))
}

fn read_assignment(r: &rusqlite::Row<'_>) -> rusqlite::Result<TagAssignmentRow> {
    Ok(TagAssignmentRow {
        item: ItemId(r.get(0)?),
        suggested: r.get::<_, i64>(1)? != 0,
        source: r.get(2)?,
        updated_at_ms: r.get(3)?,
        confidence_bps: r.get(4)?,
    })
}

/// A snapshot of `tag`, or `None` when it has more than [`SNAPSHOT_CAP`] assignments.
pub(super) fn snapshot_tag(
    conn: &rusqlite::Connection,
    tag: TagId,
) -> phoenix_core::Result<Option<TagSnapshot>> {
    let (name, group_id, parent_id): (String, Option<i64>, Option<u32>) = conn
        .query_row(
            "SELECT name, group_id, parent_id FROM tags WHERE id = ?1",
            [tag.0],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| storage_err("tag does not exist"))?;
    let promoted_children = phoenix_db::manage::direct_child_tag_ids(conn, tag)?;
    Ok(
        tag_rows(conn, tag, SNAPSHOT_CAP)?.map(|assignments| TagSnapshot {
            id: tag,
            name,
            group_id,
            parent_id: parent_id.map(TagId),
            promoted_children,
            assignments,
        }),
    )
}

/// What merging `from` into `into` will change, read before the merge; `None` when too large.
pub(super) fn unmerge_plan(
    conn: &rusqlite::Connection,
    from: TagId,
    into: TagId,
) -> phoenix_core::Result<Option<TagUnmerge>> {
    let Some(from) = snapshot_tag(conn, from)? else {
        return Ok(None);
    };
    let mut stmt = conn
        .prepare_cached(
            "SELECT it.item_id, it.suggested, it.source, it.updated_at_ms, it.confidence_bps
             FROM item_tags it JOIN item_tags f ON f.item_id = it.item_id AND f.tag_id = ?2
             WHERE it.tag_id = ?1",
        )
        .map_err(storage_err)?;
    let into_before: Vec<TagAssignmentRow> = stmt
        .query_map(params![into.0, from.id.0], read_assignment)
        .map_err(storage_err)?
        .collect::<Result<_, _>>()
        .map_err(storage_err)?;
    let had_into: HashSet<ItemId> = into_before.iter().map(|r| r.item).collect();
    let into_added = from
        .assignments
        .iter()
        .map(|r| r.item)
        .filter(|item| !had_into.contains(item))
        .collect();
    Ok(Some(TagUnmerge {
        from,
        into_before,
        into_added,
    }))
}

// ── Writes ────────────────────────────────────────────────────────────────────────────────

/// Inserts `rows` as assignments of `tag` (upserting), skipping items that no longer exist.
fn put_assignments(
    tx: &rusqlite::Transaction<'_>,
    tag: TagId,
    rows: &[TagAssignmentRow],
) -> phoenix_core::Result<()> {
    let mut stmt = tx
        .prepare_cached(
            "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
             SELECT id, ?2, ?3, ?4, ?5, ?6 FROM items WHERE id = ?1
             ON CONFLICT(item_id, tag_id) DO UPDATE SET suggested = excluded.suggested,
                 source = excluded.source, updated_at_ms = excluded.updated_at_ms,
                 confidence_bps = excluded.confidence_bps",
        )
        .map_err(storage_err)?;
    for row in rows {
        stmt.execute(params![
            row.item.0,
            tag.0,
            row.suggested,
            row.source,
            row.updated_at_ms,
            row.confidence_bps
        ])
        .map_err(storage_err)?;
    }
    Ok(())
}

/// Recreates `snap` (refused when its id or name is taken).
fn insert_tag(tx: &rusqlite::Transaction<'_>, snap: &TagSnapshot) -> phoenix_core::Result<()> {
    if let Some(reason) = tag_slot_taken(tx, snap) {
        return Err(storage_err(reason));
    }
    let group = snap.group_id.filter(|g| {
        tx.query_row("SELECT 1 FROM tag_groups WHERE id = ?1", [g], |_| Ok(()))
            .is_ok()
    });
    let parent = snap.parent_id.filter(|p| {
        tx.query_row("SELECT 1 FROM tags WHERE id = ?1", [p.0], |_| Ok(()))
            .is_ok()
    });
    tx.execute(
        "INSERT INTO tags (id, name, group_id, parent_id) VALUES (?1, ?2, ?3, ?4)",
        params![snap.id.0, snap.name, group, parent.map(|p| p.0)],
    )
    .map_err(storage_err)?;
    for &child in &snap.promoted_children {
        // Re-attach surviving direct children cleanly (skipping missing or cyclic targets).
        let _ = phoenix_db::manage::reparent_tag(tx, child, Some(snap.id));
    }
    put_assignments(tx, snap.id, &snap.assignments)
}

/// Why `snap` cannot come back as it was: its id or (case-insensitive) name is in use.
fn tag_slot_taken(conn: &rusqlite::Connection, snap: &TagSnapshot) -> Option<String> {
    if conn
        .query_row("SELECT 1 FROM tags WHERE id = ?1", [snap.id.0], |_| Ok(()))
        .is_ok()
    {
        return Some(format!("the tag “{}” was recreated since", snap.name));
    }
    if conn
        .query_row(
            "SELECT 1 FROM tags WHERE name = ?1 COLLATE NOCASE",
            [&snap.name],
            |_| Ok(()),
        )
        .is_ok()
    {
        return Some(format!("another tag is named “{}” now", snap.name));
    }
    None
}

/// Moves every item of `items` that exists through `bump_items_modified` and `tags_text`.
fn refresh_tagged_items(
    tx: &rusqlite::Transaction<'_>,
    items: impl IntoIterator<Item = ItemId>,
) -> phoenix_core::Result<()> {
    let mut ids: Vec<ItemId> = items.into_iter().collect();
    ids.sort_unstable();
    ids.dedup();
    bump_items_modified(tx, &ids, phoenix_db::items::next_item_stamp(tx, now_ms())?)?;
    let raw: Vec<i64> = ids.iter().map(|i| i64::from(i.0)).collect();
    rebuild_tags_text(tx, &raw)
}

impl LiveLibrary {
    /// Recreates a deleted tag with its id, name, group and assignments.
    pub fn restore_tag(&self, snap: &TagSnapshot) -> phoenix_core::Result<()> {
        let mut db = self.lock_writer_ready()?;
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        insert_tag(&tx, snap)?;
        refresh_tagged_items(&tx, snap.assignments.iter().map(|r| r.item))?;
        tx.commit().map_err(storage_err)
    }

    /// Takes a merge of `unmerge.from` into `into` back.
    pub fn unmerge_tag(&self, unmerge: &TagUnmerge, into: TagId) -> phoenix_core::Result<()> {
        let mut db = self.lock_writer_ready()?;
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        tag_exists(&tx, into)?;
        insert_tag(&tx, &unmerge.from)?;
        for chunk in unmerge.into_added.chunks(IN_CHUNK) {
            let sql = format!(
                "DELETE FROM item_tags WHERE tag_id = ?1 AND item_id IN ({})",
                placeholders(chunk.len())
            );
            let binds = std::iter::once(into.0).chain(chunk.iter().map(|i| i.0));
            tx.execute(&sql, rusqlite::params_from_iter(binds))
                .map_err(storage_err)?;
        }
        put_assignments(&tx, into, &unmerge.into_before)?;
        refresh_tagged_items(&tx, unmerge.from.assignments.iter().map(|r| r.item))?;
        tx.commit().map_err(storage_err)
    }

    /// Recreates deleted folders (ids, fields, colours, memberships; parents before their
    /// subfolders), then moves `children` back under `(parent, sort_order)`. Memberships of
    /// items that no longer exist are skipped; a cover that no longer exists is dropped.
    pub fn restore_folders(
        &self,
        folders: &[FolderSnapshot],
        children: &[(FolderId, FolderId, i64)],
    ) -> phoenix_core::Result<()> {
        if folders.is_empty() && children.is_empty() {
            return Ok(());
        }
        let mut db = self.lock_writer_ready()?;
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        if let Some(reason) = folders_conflict(&tx, folders) {
            return Err(storage_err(reason));
        }
        let mut pending: Vec<&FolderSnapshot> = folders.iter().collect();
        let mut placed: HashSet<FolderId> = HashSet::new();
        let mut colors = read_folder_colors(&tx);
        let mut touched: Vec<ItemId> = Vec::new();
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        while !pending.is_empty() {
            let before = pending.len();
            let mut later = Vec::new();
            for snap in pending {
                let ready = snap.parent.is_none_or(|p| {
                    placed.contains(&p)
                        || tx
                            .query_row("SELECT 1 FROM folders WHERE id = ?1", [p.0], |_| Ok(()))
                            .is_ok()
                });
                if !ready {
                    later.push(snap);
                    continue;
                }
                let cover = snap.cover_item.filter(|c| {
                    tx.query_row("SELECT 1 FROM items WHERE id = ?1", [c.0], |_| Ok(()))
                        .is_ok()
                });
                tx.execute(
                    "INSERT INTO folders (id, eagle_id, parent_id, name, description, tags_json,
                         modified_at_ms, sort_order, cover_item_id, pinned, eagle_extra_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        snap.id.0,
                        snap.eagle_id,
                        snap.parent.map(|p| p.0),
                        snap.name,
                        snap.description,
                        snap.tags_json,
                        stamp,
                        snap.sort_order,
                        cover.map(|c| c.0),
                        snap.pinned,
                        snap.eagle_extra_json,
                    ],
                )
                .map_err(storage_err)?;
                {
                    let mut stmt = tx
                        .prepare_cached(
                            "INSERT OR IGNORE INTO item_folders (item_id, folder_id, position)
                             SELECT id, ?2, ?3 FROM items WHERE id = ?1",
                        )
                        .map_err(storage_err)?;
                    for (item, position) in &snap.members {
                        if stmt
                            .execute(params![item.0, snap.id.0, position])
                            .map_err(storage_err)?
                            > 0
                        {
                            touched.push(*item);
                        }
                    }
                }
                if let Some(color) = &snap.color {
                    colors.insert(snap.id.0.to_string(), color.clone());
                }
                placed.insert(snap.id);
            }
            if later.len() == before {
                return Err(storage_err("a restored folder's parent no longer exists"));
            }
            pending = later;
        }
        for (child, parent, order) in children {
            tx.execute(
                "UPDATE folders SET parent_id = ?1, sort_order = ?2, modified_at_ms = ?3
                 WHERE id = ?4",
                params![parent.0, order, stamp, child.0],
            )
            .map_err(storage_err)?;
        }
        write_folder_colors(&tx, &colors).map_err(storage_err)?;
        bump_items_modified(&tx, &touched, stamp)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        {
            let mut names = self.folder_names.lock().unwrap_or_else(|e| e.into_inner());
            for snap in folders {
                names.insert(
                    snap.id,
                    (snap.name.clone(), snap.parent, snap.members.len() as u32),
                );
            }
            for (child, parent, _) in children {
                if let Some(entry) = names.get_mut(child) {
                    entry.1 = Some(*parent);
                }
            }
        }
        self.invalidate_all_folder_covers();
        #[cfg(not(test))]
        self.spawn_catalog_build();
        Ok(())
    }

    /// Removes, deepest first, every folder of `folders` that nothing but `imported` items and
    /// other removed folders is left in (Undo of an import, after its items went to the Trash).
    /// Returns snapshots of the removed folders, so a Redo can bring exactly those back.
    pub fn remove_import_folders(
        &self,
        folders: &[FolderId],
        imported: &[ItemId],
    ) -> phoenix_core::Result<Vec<FolderSnapshot>> {
        if folders.is_empty() {
            return Ok(Vec::new());
        }
        let imported: HashSet<u32> = imported.iter().map(|i| i.0).collect();
        let mut db = self.lock_writer_ready()?;
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        let mut remaining: Vec<u32> = folders.iter().map(|f| f.0).collect();
        let mut removed: Vec<FolderSnapshot> = Vec::new();
        loop {
            let mut progress = false;
            let mut keep = Vec::new();
            for id in remaining {
                if !tx
                    .query_row("SELECT 1 FROM folders WHERE id = ?1", [id], |_| Ok(()))
                    .is_ok()
                {
                    // Deleted since the import: nothing to remove or bring back.
                    progress = true;
                    continue;
                }
                let has_child = tx
                    .query_row("SELECT 1 FROM folders WHERE parent_id = ?1", [id], |_| {
                        Ok(())
                    })
                    .is_ok();
                let foreign_member = {
                    let mut stmt = tx
                        .prepare_cached("SELECT item_id FROM item_folders WHERE folder_id = ?1")
                        .map_err(storage_err)?;
                    let members: Vec<u32> = stmt
                        .query_map([id], |r| r.get(0))
                        .map_err(storage_err)?
                        .collect::<Result<_, _>>()
                        .map_err(storage_err)?;
                    members.iter().any(|m| !imported.contains(m))
                };
                if has_child || foreign_member {
                    keep.push(id);
                    continue;
                }
                let Some(mut snaps) = snapshot_folders(&tx, &[id])? else {
                    keep.push(id);
                    continue;
                };
                tx.execute("DELETE FROM item_folders WHERE folder_id = ?1", [id])
                    .map_err(storage_err)?;
                tx.execute("DELETE FROM folders WHERE id = ?1", [id])
                    .map_err(storage_err)?;
                removed.append(&mut snaps);
                progress = true;
            }
            remaining = keep;
            if !progress || remaining.is_empty() {
                break;
            }
        }
        if !removed.is_empty() {
            let mut colors: BTreeMap<String, String> = read_folder_colors(&tx);
            let before = colors.len();
            for snap in &removed {
                colors.remove(&snap.id.0.to_string());
            }
            if colors.len() != before {
                write_folder_colors(&tx, &colors).map_err(storage_err)?;
            }
        }
        tx.commit().map_err(storage_err)?;
        drop(db);
        if !removed.is_empty() {
            let mut names = self.folder_names.lock().unwrap_or_else(|e| e.into_inner());
            for snap in &removed {
                names.remove(&snap.id);
            }
            drop(names);
            self.invalidate_all_folder_covers();
            #[cfg(not(test))]
            self.spawn_catalog_build();
        }
        Ok(removed)
    }

    /// Why `edit` can no longer run against this library (`None` when it can): an item, tag or
    /// folder it names is gone, or a tag / folder it would recreate exists again. Steps are
    /// values recorded earlier (maybe before a restart or an Eagle sync), so this runs before
    /// every Undo and Redo.
    pub fn undo_conflict(&self, edit: &Edit, check: &StepCheck) -> Option<String> {
        let db = self.aux();
        edit_conflict(db.conn(), edit).or_else(|| identity_conflict(db.conn(), check))
    }

    /// Recheck the journal identities inside the write transaction. Between a preview
    /// or history preflight and BEGIN IMMEDIATE, even a matching name can be a new item.
    pub(in crate::library) fn check_rename_items(
        conn: &rusqlite::Connection,
        ids: &[ItemId],
        check: &StepCheck,
    ) -> phoenix_core::Result<()> {
        let current = items_identity(conn, ids);
        if current.len() != ids.len()
            || current.iter().any(|pair| {
                check
                    .items
                    .binary_search_by_key(&pair.0.0, |(id, _)| id.0)
                    .ok()
                    .is_none_or(|index| check.items[index] != *pair)
            })
        {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "An item was replaced or removed. Reopen Rename.".into(),
            ));
        }
        Ok(())
    }

    /// Who the items, tags and folders `edit` names are now (see [`StepCheck`]): taken when a
    /// step is put on a stack, compared by [`Self::undo_conflict`] before it runs.
    pub fn step_check(&self, edit: &Edit) -> StepCheck {
        let mut refs = Refs::default();
        edit_refs(edit, &mut refs);
        let db = self.aux();
        let conn = db.conn();
        StepCheck {
            items: items_identity(conn, &refs.items),
            tags: refs
                .tags
                .into_iter()
                .filter_map(|id| Some((id, tag_name(conn, id)?)))
                .collect(),
            folders: refs
                .folders
                .into_iter()
                .filter_map(|id| {
                    let (eagle_id, name) = folder_identity(conn, id)?;
                    Some((id, eagle_id, name))
                })
                .collect(),
        }
    }
}

/// The items, tags and folders an edit names (sorted, without duplicates once collected).
#[derive(Default)]
struct Refs {
    items: Vec<ItemId>,
    tags: Vec<TagId>,
    folders: Vec<FolderId>,
}

fn edit_refs(edit: &Edit, out: &mut Refs) {
    match edit {
        Edit::Rating(v) => out.items.extend(v.iter().map(|(i, _)| *i)),
        Edit::Favourite(v) | Edit::Seen(v) => out.items.extend(v.iter().map(|(i, _)| *i)),
        Edit::Names(v) => out.items.extend(v.iter().map(|(i, _)| *i)),
        Edit::Annotations(v) | Edit::Urls(v) => out.items.extend(v.iter().map(|(i, _)| *i)),
        Edit::Name(id, _)
        | Edit::Annotation(id, _)
        | Edit::Url(id, _)
        | Edit::Image(id, _)
        | Edit::Thumbnail(id, _) => {
            out.items.push(*id);
        }
        Edit::ReviewedTags { batch, .. } => {
            out.items.extend(batch.entries.iter().map(|e| e.item));
            out.tags.extend(batch.entries.iter().filter_map(|e| e.tag));
        }
        Edit::AddTag { ids, tag } | Edit::RemoveTag { ids, tag } => {
            out.items.extend(ids);
            out.tags.push(*tag);
        }
        Edit::AddToFolder { ids, folder } | Edit::RemoveFromFolder { ids, folder } => {
            out.items.extend(ids);
            out.folders.push(*folder);
        }
        Edit::FolderPositions { folder, positions } => {
            out.folders.push(*folder);
            out.items.extend(positions.iter().map(|(i, _)| *i));
        }
        Edit::Trash(ids) | Edit::Restore(ids) => out.items.extend(ids),
        Edit::UndoImport { items, folders } => {
            out.items.extend(items);
            out.folders.extend(folders);
        }
        Edit::RedoImport { items, folders } => {
            out.items.extend(items);
            snapshot_refs(folders, out);
        }
        Edit::RenameFolder(id, _) | Edit::DeleteFolder { id, .. } => out.folders.push(*id),
        Edit::MoveFolder { id, parent, .. } => {
            out.folders.push(*id);
            out.folders.extend(parent);
        }
        Edit::RestoreFolders { folders, children } => {
            snapshot_refs(folders, out);
            out.folders
                .extend(children.iter().map(|(child, _, _)| *child));
        }
        Edit::RenameTag(id, _) | Edit::DeleteTag(id) => out.tags.push(*id),
        Edit::ReparentTag { id, parent } => {
            out.tags.push(*id);
            out.tags.extend(*parent);
        }
        Edit::MergeTag { from, into } => out.tags.extend([*from, *into]),
        Edit::RestoreTag(snap) => out.items.extend(snap.assignments.iter().map(|a| a.item)),
        Edit::UnmergeTag { unmerge, into } => {
            out.tags.push(*into);
            out.items
                .extend(unmerge.from.assignments.iter().map(|a| a.item));
            out.items.extend(unmerge.into_before.iter().map(|a| a.item));
            out.items.extend(&unmerge.into_added);
        }
        // Presets live in schema_meta and moodboards live in boards.json (no SQLite row identity).
        Edit::RestoreSmartFolder { .. }
        | Edit::DeleteSmartFolder(_)
        | Edit::SmartFolderFilter(_)
        | Edit::BoardItems { .. } => {}
        Edit::Comment { item, .. } => out.items.push(*item),
        Edit::Many(list) => list.iter().for_each(|e| edit_refs(e, out)),
    }
}

/// What recreated folders point at that already exists: their items, covers and outside
/// parents (the folders themselves do not exist yet).
fn snapshot_refs(folders: &[FolderSnapshot], out: &mut Refs) {
    let ids: HashSet<FolderId> = folders.iter().map(|f| f.id).collect();
    for f in folders {
        out.items.extend(f.members.iter().map(|(i, _)| *i));
        out.items.extend(f.cover_item);
        out.folders.extend(f.parent.filter(|p| !ids.contains(p)));
    }
}

/// The `eagle_id` of those of `ids` that are in the library, by id.
fn item_eagle_ids(conn: &rusqlite::Connection, ids: &[ItemId]) -> Vec<(ItemId, String)> {
    let mut unique: Vec<u32> = ids.iter().map(|i| i.0).collect();
    unique.sort_unstable();
    unique.dedup();
    let mut rows: Vec<(ItemId, String)> = Vec::with_capacity(unique.len());
    for chunk in unique.chunks(IN_CHUNK) {
        let sql = format!(
            "SELECT id, eagle_id FROM items WHERE id IN ({})",
            placeholders(chunk.len())
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        if let Ok(found) = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            Ok((ItemId(r.get(0)?), r.get(1)?))
        }) {
            rows.extend(found.flatten());
        }
    }
    rows.sort_unstable_by_key(|(id, _)| id.0);
    rows
}

/// FNV-1a of an Eagle id, folded to 32 bits: stable across builds, so a step read back after
/// an update still checks, and small enough to keep one per item.
fn eagle_hash(eagle_id: &str) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in eagle_id.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash ^ (hash >> 32)) as u32
}

fn items_identity(conn: &rusqlite::Connection, ids: &[ItemId]) -> Vec<(ItemId, u32)> {
    item_eagle_ids(conn, ids)
        .into_iter()
        .map(|(id, eagle_id)| (id, eagle_hash(&eagle_id)))
        .collect()
}

fn tag_name(conn: &rusqlite::Connection, id: TagId) -> Option<String> {
    conn.query_row("SELECT name FROM tags WHERE id = ?1", [id.0], |r| r.get(0))
        .ok()
}

fn folder_identity(conn: &rusqlite::Connection, id: FolderId) -> Option<(Option<String>, String)> {
    conn.query_row(
        "SELECT eagle_id, name FROM folders WHERE id = ?1",
        [id.0],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .ok()
}

/// Why the rows `check` names are not the ones the step was recorded against any more: an id
/// that now belongs to another item, tag or folder, or a tag or folder that is gone. An item
/// that is simply gone is not a conflict here (a restore skips it; an edit of it is refused by
/// `edit_conflict`).
fn identity_conflict(conn: &rusqlite::Connection, check: &StepCheck) -> Option<String> {
    for (id, name) in &check.tags {
        match tag_name(conn, *id) {
            None => return Some(format!("the tag “{name}” no longer exists")),
            Some(now) if now != *name => {
                return Some(format!("the tag “{name}” is now “{now}”"));
            }
            Some(_) => {}
        }
    }
    for (id, eagle_id, name) in &check.folders {
        match folder_identity(conn, *id) {
            None => return Some(format!("the folder “{name}” no longer exists")),
            // An Eagle folder keeps its Eagle id through renames; a Suzaku folder has only
            // its name to tell it from a new folder that took its id.
            Some((now_eagle, now_name)) => {
                let same = match eagle_id {
                    Some(eagle_id) => now_eagle.as_ref() == Some(eagle_id),
                    None => now_name == *name,
                };
                if !same {
                    return Some(format!("the folder “{name}” was replaced by “{now_name}”"));
                }
            }
        }
    }
    if !check.items.is_empty() {
        let ids: Vec<ItemId> = check.items.iter().map(|(id, _)| *id).collect();
        let now: std::collections::HashMap<ItemId, u32> =
            items_identity(conn, &ids).into_iter().collect();
        let replaced = check
            .items
            .iter()
            .filter(|(id, hash)| now.get(id).is_some_and(|h| h != hash))
            .count();
        match replaced {
            0 => {}
            1 => return Some("an item it changes was replaced by another item".to_string()),
            n => return Some(format!("{n} items it changes were replaced by other items")),
        }
    }
    None
}

/// Why `folders` cannot be recreated as they were.
fn folders_conflict(conn: &rusqlite::Connection, folders: &[FolderSnapshot]) -> Option<String> {
    let ids: HashSet<FolderId> = folders.iter().map(|f| f.id).collect();
    for snap in folders {
        if folder_exists(conn, snap.id) {
            return Some(format!(
                "the folder id of “{}” is used by another folder now",
                snap.name
            ));
        }
        if let Some(eagle_id) = &snap.eagle_id
            && conn
                .query_row(
                    "SELECT 1 FROM folders WHERE eagle_id = ?1",
                    [eagle_id],
                    |_| Ok(()),
                )
                .is_ok()
        {
            return Some(format!("the folder “{}” exists again", snap.name));
        }
        if let Some(parent) = snap.parent
            && !ids.contains(&parent)
            && !folder_exists(conn, parent)
        {
            return Some(format!("the parent of “{}” no longer exists", snap.name));
        }
    }
    None
}

/// Whether `folder` is `root` or lies somewhere under it.
fn folder_within(conn: &rusqlite::Connection, folder: FolderId, root: FolderId) -> bool {
    let mut at = Some(folder);
    // Bounded: a damaged tree with a cycle must not hang the check.
    for _ in 0..10_000 {
        let Some(id) = at else {
            return false;
        };
        if id == root {
            return true;
        }
        at = conn
            .query_row("SELECT parent_id FROM folders WHERE id = ?1", [id.0], |r| {
                r.get::<_, Option<u32>>(0)
            })
            .ok()
            .flatten()
            .map(FolderId);
    }
    true
}

fn folder_exists(conn: &rusqlite::Connection, id: FolderId) -> bool {
    conn.query_row("SELECT 1 FROM folders WHERE id = ?1", [id.0], |_| Ok(()))
        .is_ok()
}

fn tag_present(conn: &rusqlite::Connection, id: TagId) -> bool {
    conn.query_row("SELECT 1 FROM tags WHERE id = ?1", [id.0], |_| Ok(()))
        .is_ok()
}

/// How many of `ids` are not in the library (trashed items count as present).
fn missing_items(conn: &rusqlite::Connection, ids: impl IntoIterator<Item = ItemId>) -> usize {
    let mut unique: Vec<u32> = ids.into_iter().map(|i| i.0).collect();
    unique.sort_unstable();
    unique.dedup();
    let mut found = 0usize;
    for chunk in unique.chunks(IN_CHUNK) {
        let sql = format!(
            "SELECT COUNT(*) FROM items WHERE id IN ({})",
            placeholders(chunk.len())
        );
        found += conn
            .query_row(&sql, rusqlite::params_from_iter(chunk.iter()), |r| {
                r.get::<_, i64>(0)
            })
            .map_or(0, |n| n as usize);
    }
    unique.len().saturating_sub(found)
}

fn items_conflict(
    conn: &rusqlite::Connection,
    ids: impl IntoIterator<Item = ItemId>,
) -> Option<String> {
    match missing_items(conn, ids) {
        0 => None,
        1 => Some("an item it changed is no longer in the library".to_string()),
        n => Some(format!("{n} items it changed are no longer in the library")),
    }
}

fn tag_conflict(conn: &rusqlite::Connection, tag: TagId) -> Option<String> {
    (!tag_present(conn, tag)).then(|| "the tag it changed no longer exists".to_string())
}

fn folder_conflict(conn: &rusqlite::Connection, folder: FolderId) -> Option<String> {
    (!folder_exists(conn, folder)).then(|| "the folder it changed no longer exists".to_string())
}

fn edit_conflict(conn: &rusqlite::Connection, edit: &Edit) -> Option<String> {
    match edit {
        Edit::Rating(v) => items_conflict(conn, v.iter().map(|(i, _)| *i)),
        Edit::Favourite(v) | Edit::Seen(v) => items_conflict(conn, v.iter().map(|(i, _)| *i)),
        Edit::Names(v) => items_conflict(conn, v.iter().map(|(i, _)| *i)),
        Edit::Annotations(v) | Edit::Urls(v) => items_conflict(conn, v.iter().map(|(i, _)| *i)),
        Edit::Name(id, _)
        | Edit::Annotation(id, _)
        | Edit::Url(id, _)
        | Edit::Image(id, _)
        | Edit::Thumbnail(id, _) => items_conflict(conn, [*id]),
        // A review page's own write matches its exact rows and leaves anything else alone.
        Edit::ReviewedTags { .. } => None,
        Edit::AddTag { ids, tag } | Edit::RemoveTag { ids, tag } => {
            tag_conflict(conn, *tag).or_else(|| items_conflict(conn, ids.iter().copied()))
        }
        Edit::AddToFolder { ids, folder } | Edit::RemoveFromFolder { ids, folder } => {
            folder_conflict(conn, *folder).or_else(|| items_conflict(conn, ids.iter().copied()))
        }
        Edit::FolderPositions { folder, positions } => folder_conflict(conn, *folder)
            .or_else(|| items_conflict(conn, positions.iter().map(|(i, _)| *i))),
        Edit::Trash(ids) | Edit::Restore(ids) => items_conflict(conn, ids.iter().copied()),
        Edit::UndoImport { items, .. } => items_conflict(conn, items.iter().copied()),
        Edit::RedoImport { items, folders } => {
            folders_conflict(conn, folders).or_else(|| items_conflict(conn, items.iter().copied()))
        }
        Edit::RenameFolder(id, _) | Edit::DeleteFolder { id, .. } => folder_conflict(conn, *id),
        Edit::MoveFolder { id, parent, .. } => folder_conflict(conn, *id).or_else(|| {
            let parent = (*parent)?;
            if !folder_exists(conn, parent) {
                return Some("the folder it moves into no longer exists".to_string());
            }
            folder_within(conn, parent, *id)
                .then(|| "the folder it moves into is now inside the moved folder".to_string())
        }),
        Edit::RestoreFolders { folders, .. } => folders_conflict(conn, folders),
        Edit::RenameTag(id, name) => tag_conflict(conn, *id).or_else(|| {
            conn.query_row(
                "SELECT 1 FROM tags WHERE name = ?1 COLLATE NOCASE AND id != ?2",
                params![name.trim(), id.0],
                |_| Ok(()),
            )
            .is_ok()
            .then(|| format!("another tag is named “{}” now", name.trim()))
        }),
        Edit::ReparentTag { id, parent } => tag_conflict(conn, *id).or_else(|| {
            let parent = (*parent)?;
            if let Some(reason) = tag_conflict(conn, parent) {
                return Some(reason);
            }
            let descendants =
                phoenix_db::tags::list_descendant_tag_ids_in_conn(conn, *id).unwrap_or_default();
            descendants
                .contains(&parent)
                .then(|| "the target tag is now inside the moved tag".to_string())
        }),
        Edit::DeleteTag(id) => tag_conflict(conn, *id),
        Edit::MergeTag { from, into } => {
            tag_conflict(conn, *from).or_else(|| tag_conflict(conn, *into))
        }
        Edit::RestoreTag(snap) => tag_slot_taken(conn, snap),
        Edit::UnmergeTag { unmerge, into } => {
            tag_conflict(conn, *into).or_else(|| tag_slot_taken(conn, &unmerge.from))
        }
        Edit::RestoreSmartFolder { .. }
        | Edit::DeleteSmartFolder(_)
        | Edit::SmartFolderFilter(_)
        | Edit::BoardItems { .. } => None,
        Edit::Comment { item, .. } => items_conflict(conn, [*item]),
        Edit::Many(list) => list.iter().find_map(|e| edit_conflict(conn, e)),
    }
}
