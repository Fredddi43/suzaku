//! Library management on top of [`LiveLibrary`]: batched item edits, folder delete / move, tag
//! rename / merge / delete, trash restore and Empty Trash. Everything here writes only to
//! Suzaku's own SQLite database; the one exception is [`LiveLibrary::empty_trash`], which also
//! removes Suzaku's own copies under `<data_dir>/uploads/` (never a file of the Eagle library).

mod reviewed_tags;
mod undo_support;
pub use reviewed_tags::{Assignment, ReviewedTags};
pub use undo_support::{FolderSnapshot, TagSnapshot, TagUnmerge};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use phoenix_core::{FolderId, ItemId, TagGroup, TagGroupId, TagId};
use rusqlite::params;

use super::{LiveLibrary, WriteStamp, bump_items_modified, now_ms, storage_err};

/// Rows per `WHERE id IN (...)` statement. Far below SQLite's bound-parameter limit.
const IN_CHUNK: usize = 500;

pub(super) use phoenix_db::manage::{read_folder_colors, write_folder_colors};

/// Library-wide counters shown in the sidebar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LibraryCounts {
    pub total_items: u32,
    pub favourites: u32,
    pub trash: u32,
    pub unsorted: u32,
    pub untagged: u32,
}

/// The editable fields of one item, captured before an edit so Undo can restore them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemEditState {
    pub id: ItemId,
    pub rating: u8,
    pub favourite: bool,
    pub seen: bool,
    pub name: String,
    pub annotation: Option<String>,
    pub url: Option<String>,
    pub trashed_at_ms: Option<i64>,
}

pub use phoenix_db::manage::FolderDeleteMode;

/// What [`LiveLibrary::delete_folder`] changed, so the UI can mirror it in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderDeleteReport {
    /// Every removed folder (the folder itself first).
    pub removed: Vec<FolderId>,
    /// Surviving subfolders with their new parent and sort order.
    pub reparented: Vec<(FolderId, Option<FolderId>, i32)>,
    /// `item_folders` edges removed. The items themselves stay in the library.
    pub detached_edges: usize,
    /// The removed folders as they were (for Undo); `None` when they held too many items to
    /// keep (see `undo_support::SNAPSHOT_CAP`).
    pub snapshots: Option<Vec<FolderSnapshot>>,
    /// Subfolders moved up by [`FolderDeleteMode::Reparent`]: `(subfolder, its old parent, its
    /// old sort order)`.
    pub moved_children: Vec<(FolderId, FolderId, i64)>,
}

/// How a tag rename ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagRenameOutcome {
    Renamed,
    /// The new name was only a case change of the same tag.
    CaseChanged,
}

/// What [`LiveLibrary::merge_tags`] changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagMergeReport {
    /// Items that carried the merged-away tag (now carrying the target tag).
    pub items: usize,
    /// How to take the merge back; `None` when the tag had too many items to keep.
    pub undo: Option<TagUnmerge>,
}

/// What [`LiveLibrary::empty_trash`] would remove and what it would leave, for the confirmation
/// dialog (see [`LiveLibrary::trash_plan`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmptyTrashPlan {
    /// Trashed items Empty Trash deletes.
    pub purge: u32,
    /// Trashed items it leaves: Eagle's own trash, still there in the Eagle library.
    pub kept: u32,
    /// The ids counted in `purge`. Confirming the dialog deletes exactly these (still trashed
    /// and still purgeable at that moment): an item trashed after the dialog was counted is
    /// not swept up in a deletion the user never saw a number for.
    pub purge_ids: Vec<i64>,
}

/// What [`LiveLibrary::empty_trash`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmptyTrashReport {
    /// Database rows deleted.
    pub rows_deleted: usize,
    /// Suzaku-owned `uploads/<id>.info` directories deleted.
    pub files_deleted: usize,
    /// Directories left alone because they were not provably Suzaku's own copies.
    pub files_skipped: usize,
    /// Trashed items kept because they are still in Eagle's own trash (mirrored in by the
    /// sync, Eagle files still present): they are Eagle's to empty. Items the sync flagged
    /// missing (the Eagle files are gone) are deleted with the rest.
    pub kept_synced: usize,
}

/// A flag column an edit sets for a group of items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flag {
    Rating,
    Favourite,
    Seen,
}

impl Flag {
    fn column(self) -> &'static str {
        match self {
            Self::Rating => "rating",
            Self::Favourite => "favourite",
            Self::Seen => "seen",
        }
    }
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

/// Rewrites `items.tags_text` (space-joined, name-sorted tag names) for `ids`, in the caller's
/// transaction. FTS follows through the `items_fts_au` trigger.
fn rebuild_tags_text(tx: &rusqlite::Transaction<'_>, ids: &[i64]) -> phoenix_core::Result<()> {
    for chunk in ids.chunks(IN_CHUNK) {
        let sql = format!(
            "UPDATE items SET tags_text = COALESCE((
                 SELECT group_concat(name, ' ') FROM (
                     SELECT t.name AS name FROM item_tags it JOIN tags t ON t.id = it.tag_id
                     WHERE it.item_id = items.id ORDER BY t.name)), '')
             WHERE id IN ({})",
            placeholders(chunk.len())
        );
        tx.execute(&sql, rusqlite::params_from_iter(chunk.iter()))
            .map_err(storage_err)?;
    }
    Ok(())
}

fn item_ids_with_tag(tx: &rusqlite::Transaction<'_>, tag: TagId) -> phoenix_core::Result<Vec<i64>> {
    let mut stmt = tx
        .prepare("SELECT item_id FROM item_tags WHERE tag_id = ?1")
        .map_err(storage_err)?;
    stmt.query_map([tag.0], |r| r.get::<_, i64>(0))
        .map_err(storage_err)?
        .collect::<Result<_, _>>()
        .map_err(storage_err)
}

impl LiveLibrary {
    // ── Counters ─────────────────────────────────────────────────────────────────────────

    /// The sidebar counters — O(1) from the in-memory [`FastCatalog`] when fresh, else SQLite.
    pub fn library_counts(&self) -> LibraryCounts {
        self.library_counts_excluding(&[])
    }

    /// Sidebar counters excluding items belonging to any folder in `excluded_folders`.
    pub fn library_counts_excluding(&self, excluded_folders: &[FolderId]) -> LibraryCounts {
        if let Some(counts) = self.with_fresh_catalog(|cat| cat.counts_excluding(excluded_folders))
        {
            return counts;
        }
        count_all_excluding(self.aux().conn(), excluded_folders)
    }

    // ── Reading edit state (for Undo) ────────────────────────────────────────────────────

    /// The editable fields of `ids` as they are in the database now.
    pub fn item_edit_states(&self, ids: &[ItemId]) -> HashMap<ItemId, ItemEditState> {
        let db = self.aux();
        let mut out = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(IN_CHUNK) {
            let sql = format!(
                "SELECT id, rating, favourite, seen, name, annotation, url, trashed_at_ms
                 FROM items WHERE id IN ({})",
                placeholders(chunk.len())
            );
            let Ok(mut stmt) = db.conn().prepare(&sql) else {
                continue;
            };
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter().map(|i| i.0)), |r| {
                Ok(ItemEditState {
                    id: ItemId(r.get::<_, u32>(0)?),
                    rating: r.get::<_, i64>(1)?.clamp(0, 5) as u8,
                    favourite: r.get::<_, i64>(2)? != 0,
                    seen: r.get::<_, i64>(3)? != 0,
                    name: r.get(4)?,
                    annotation: r.get(5)?,
                    url: r.get(6)?,
                    trashed_at_ms: r.get(7)?,
                })
            });
            if let Ok(rows) = rows {
                for state in rows.flatten() {
                    out.insert(state.id, state);
                }
            }
        }
        out
    }

    /// Which of `ids` carry the (confirmed or suggested) tag `tag`.
    pub fn items_with_tag(&self, ids: &[ItemId], tag: TagId) -> HashSet<ItemId> {
        self.members_of(
            ids,
            "SELECT item_id FROM item_tags WHERE tag_id = ? AND item_id IN",
            tag.0,
        )
    }

    /// Which of `ids` are filed in `folder`.
    pub fn items_in_folder(&self, ids: &[ItemId], folder: FolderId) -> HashSet<ItemId> {
        self.members_of(
            ids,
            "SELECT item_id FROM item_folders WHERE folder_id = ? AND item_id IN",
            folder.0,
        )
    }

    fn members_of(&self, ids: &[ItemId], sql_prefix: &str, key: u32) -> HashSet<ItemId> {
        let db = self.aux();
        let mut out = HashSet::new();
        for chunk in ids.chunks(IN_CHUNK) {
            let sql = format!("{sql_prefix} ({})", placeholders(chunk.len()));
            let Ok(mut stmt) = db.conn().prepare(&sql) else {
                continue;
            };
            let binds = std::iter::once(key).chain(chunk.iter().map(|i| i.0));
            if let Ok(rows) =
                stmt.query_map(rusqlite::params_from_iter(binds), |r| r.get::<_, u32>(0))
            {
                out.extend(rows.flatten().map(ItemId));
            }
        }
        out
    }

    // ── Batched flag edits (one transaction, chunked `WHERE id IN (...)`) ────────────────

    /// Sets `flag` per item in ONE transaction: ids are grouped by value so each group is a
    /// handful of `UPDATE ... WHERE id IN (...)` statements instead of one statement per item.
    fn set_flags(&self, flag: Flag, pairs: &[(ItemId, i64)]) -> phoenix_core::Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let mut groups: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (id, value) in pairs {
            groups.entry(*value).or_default().push(i64::from(id.0));
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        for (value, ids) in groups {
            for chunk in ids.chunks(IN_CHUNK) {
                let sql = format!(
                    "UPDATE items SET {col} = ?1, modified_at_ms = ?2 WHERE id IN ({ph})",
                    col = flag.column(),
                    ph = placeholders(chunk.len())
                );
                let binds = [value, stamp].into_iter().chain(chunk.iter().copied());
                tx.execute(&sql, rusqlite::params_from_iter(binds))
                    .map_err(storage_err)?;
            }
        }
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| match flag {
            Flag::Rating => {
                let rated: Vec<(ItemId, u8)> = pairs
                    .iter()
                    .map(|&(id, v)| (id, v.clamp(0, 5) as u8))
                    .collect();
                cat.set_ratings_batch(&rated, stamp);
            }
            Flag::Favourite => {
                for (id, value) in pairs {
                    cat.set_favorite(&[*id], *value != 0);
                }
                let touched: Vec<ItemId> = pairs.iter().map(|&(id, _)| id).collect();
                cat.touch_modified(&touched, stamp);
            }
            Flag::Seen => {
                for (id, value) in pairs {
                    cat.set_seen(&[*id], *value != 0);
                }
                let touched: Vec<ItemId> = pairs.iter().map(|&(id, _)| id).collect();
                cat.touch_modified(&touched, stamp);
            }
        });
        Ok(())
    }

    pub fn batch_set_rating(&self, ids: &[ItemId], rating: u8) -> phoenix_core::Result<()> {
        let value = i64::from(rating.min(5));
        self.set_flags(
            Flag::Rating,
            &ids.iter().map(|i| (*i, value)).collect::<Vec<_>>(),
        )
    }

    pub fn batch_set_favourite(&self, ids: &[ItemId], fav: bool) -> phoenix_core::Result<()> {
        let value = i64::from(fav);
        self.set_flags(
            Flag::Favourite,
            &ids.iter().map(|i| (*i, value)).collect::<Vec<_>>(),
        )
    }

    pub fn batch_set_seen(&self, ids: &[ItemId], seen: bool) -> phoenix_core::Result<()> {
        let value = i64::from(seen);
        self.set_flags(
            Flag::Seen,
            &ids.iter().map(|i| (*i, value)).collect::<Vec<_>>(),
        )
    }

    /// Per-item ratings (Undo / Redo), one transaction.
    pub fn set_ratings(&self, pairs: &[(ItemId, u8)]) -> phoenix_core::Result<()> {
        let pairs: Vec<_> = pairs
            .iter()
            .map(|(i, v)| (*i, i64::from((*v).min(5))))
            .collect();
        self.set_flags(Flag::Rating, &pairs)
    }

    /// Per-item favourite flags (Undo / Redo), one transaction.
    pub fn set_favourites(&self, pairs: &[(ItemId, bool)]) -> phoenix_core::Result<()> {
        let pairs: Vec<_> = pairs.iter().map(|(i, v)| (*i, i64::from(*v))).collect();
        self.set_flags(Flag::Favourite, &pairs)
    }

    /// Per-item seen flags (Undo / Redo), one transaction.
    pub fn set_seens(&self, pairs: &[(ItemId, bool)]) -> phoenix_core::Result<()> {
        let pairs: Vec<_> = pairs.iter().map(|(i, v)| (*i, i64::from(*v))).collect();
        self.set_flags(Flag::Seen, &pairs)
    }

    /// Marks `ids` trashed at `now_ms` (`Some`) or restores them (`None`) in one transaction.
    fn set_trashed(&self, ids: &[ItemId], trashed_at: Option<i64>) -> phoenix_core::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        for chunk in ids.chunks(IN_CHUNK) {
            let sql = format!(
                "UPDATE items SET trashed_at_ms = ?1, modified_at_ms = ?2 WHERE id IN ({})",
                placeholders(chunk.len())
            );
            let binds: Vec<rusqlite::types::Value> = [
                trashed_at.map_or(
                    rusqlite::types::Value::Null,
                    rusqlite::types::Value::Integer,
                ),
                rusqlite::types::Value::Integer(stamp),
            ]
            .into_iter()
            .chain(
                chunk
                    .iter()
                    .map(|i| rusqlite::types::Value::Integer(i64::from(i.0))),
            )
            .collect();
            tx.execute(&sql, rusqlite::params_from_iter(binds.iter()))
                .map_err(storage_err)?;
        }
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.set_trashed(ids, trashed_at.is_some());
            cat.touch_modified(ids, stamp);
        });
        if trashed_at.is_some() {
            self.invalidate_folder_covers_for_items(ids);
            self.remove_siglip2_embeddings(ids);
        } else {
            // Restoring an item may reinstate an earlier-ID or pinned cover for its folder.
            self.invalidate_all_folder_covers();
            self.enqueue_siglip2_items(ids, phoenix_ai::scheduler::BackfillPriority::CurrentFolder);
        }
        Ok(())
    }

    pub fn batch_move_to_trash(&self, ids: &[ItemId], now_ms: i64) -> phoenix_core::Result<()> {
        self.set_trashed(ids, Some(now_ms))
    }

    /// Restores items from Suzaku's trash (one transaction).
    pub fn restore_from_trash(&self, ids: &[ItemId]) -> phoenix_core::Result<()> {
        self.set_trashed(ids, None)
    }

    /// Every trashed item id, newest id last.
    pub fn trashed_ids(&self) -> Vec<ItemId> {
        let db = self.aux();
        db.conn()
            .prepare("SELECT id FROM items WHERE trashed_at_ms IS NOT NULL ORDER BY id")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get::<_, u32>(0))
                    .map(|rows| rows.flatten().map(ItemId).collect())
            })
            .unwrap_or_default()
    }

    /// Restores every trashed item in one statement and returns their ids.
    pub fn restore_all_from_trash(&self) -> phoenix_core::Result<Vec<ItemId>> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        // Collect exactly what this write changed under the same lock.
        let mut ids = tx
            .prepare(
                "UPDATE items SET trashed_at_ms = NULL, modified_at_ms = ?1
             WHERE trashed_at_ms IS NOT NULL RETURNING id",
            )
            .and_then(|mut stmt| {
                stmt.query_map([stamp], |r| r.get::<_, u32>(0).map(ItemId))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(storage_err)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        ids.sort_unstable_by_key(|id| id.0);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.set_trashed(&ids, false);
            cat.touch_modified(&ids, stamp);
        });
        self.invalidate_all_folder_covers();
        Ok(ids)
    }

    // ── Batched tag edits ────────────────────────────────────────────────────────────────

    /// Adds the existing tag `tag` to every item in `ids` (confirmed, source `user`), one
    /// transaction including the `tags_text` refresh.
    pub fn batch_add_tag_id(
        &self,
        ids: &[ItemId],
        tag: TagId,
        stamp: i64,
    ) -> phoenix_core::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let (pre_dv, stamp) = self.add_tag_rows(ids, tag, stamp)?;
        self.with_catalog_mut(pre_dv, |cat| {
            cat.add_tag(ids, tag);
            cat.touch_modified(ids, stamp);
        });
        Ok(())
    }

    /// The database half of [`Self::batch_add_tag_id`] (no catalog patch). Returns the
    /// write stamp read under SQLite's write lock, the proof the catalog patch needs.
    fn add_tag_rows(
        &self,
        ids: &[ItemId],
        tag: TagId,
        stamp: i64,
    ) -> phoenix_core::Result<(WriteStamp, i64)> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        tag_exists(&tx, tag)?;
        let modified = phoenix_db::items::next_item_stamp(&tx, stamp.max(now_ms()))?;
        insert_tag_rows(&tx, ids, tag, stamp, modified)?;
        let raw: Vec<i64> = ids.iter().map(|i| i64::from(i.0)).collect();
        rebuild_tags_text(&tx, &raw)?;
        tx.commit().map_err(storage_err)?;
        Ok((pre_dv, modified))
    }

    /// Adds the tag named `tag_name` (created when missing, keeping an existing group) to every
    /// item in `ids` in one transaction.
    pub fn batch_add_tag(
        &self,
        ids: &[ItemId],
        tag_name: &str,
        stamp: i64,
    ) -> phoenix_core::Result<TagId> {
        let tag_name = tag_name.trim();
        if tag_name.is_empty() {
            return Err(storage_err("tag name must not be empty"));
        }
        // The tag row and its assignments are one transaction (and one catalog patch).
        let (tag, pre_dv, stamp) = {
            let mut db = self.lock_writer_ready()?;
            let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
            let tag = super::find_or_insert_tag_preserving_group(&tx, tag_name)?;
            tag_exists(&tx, tag)?;
            let modified = phoenix_db::items::next_item_stamp(&tx, stamp.max(now_ms()))?;
            insert_tag_rows(&tx, ids, tag, stamp, modified)?;
            let raw: Vec<i64> = ids.iter().map(|i| i64::from(i.0)).collect();
            rebuild_tags_text(&tx, &raw)?;
            tx.commit().map_err(storage_err)?;
            (tag, pre_dv, modified)
        };
        self.with_catalog_mut(pre_dv, |cat| {
            cat.upsert_tag_name(tag, tag_name);
            cat.add_tag(ids, tag);
            cat.touch_modified(ids, stamp);
        });
        Ok(tag)
    }

    /// Removes `tag` from every item in `ids`, one transaction.
    pub fn batch_remove_tag(&self, ids: &[ItemId], tag: TagId) -> phoenix_core::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        for chunk in ids.chunks(IN_CHUNK) {
            let sql = format!(
                "DELETE FROM item_tags WHERE tag_id = ?1 AND item_id IN ({})",
                placeholders(chunk.len())
            );
            let binds = std::iter::once(tag.0).chain(chunk.iter().map(|i| i.0));
            tx.execute(&sql, rusqlite::params_from_iter(binds))
                .map_err(storage_err)?;
        }
        bump_items_modified(&tx, ids, stamp)?;
        let raw: Vec<i64> = ids.iter().map(|i| i64::from(i.0)).collect();
        rebuild_tags_text(&tx, &raw)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.remove_tag(ids, tag);
            cat.touch_modified(ids, stamp);
        });
        Ok(())
    }

    // ── Folder membership ────────────────────────────────────────────────────────────────

    /// Moves `ids` into `to`: removes them from `from` (when given) and files them in `to`, in
    /// one transaction, so a failure never leaves an item in neither folder.
    pub fn move_items_to_folder(
        &self,
        ids: &[ItemId],
        from: Option<FolderId>,
        to: FolderId,
    ) -> phoenix_core::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let exists: bool = tx
            .query_row("SELECT 1 FROM folders WHERE id = ?1", [to.0], |_| Ok(true))
            .unwrap_or(false);
        if !exists {
            return Err(storage_err("folder does not exist"));
        }
        if let Some(from) = from.filter(|f| *f != to) {
            for chunk in ids.chunks(IN_CHUNK) {
                let sql = format!(
                    "DELETE FROM item_folders WHERE folder_id = ?1 AND item_id IN ({})",
                    placeholders(chunk.len())
                );
                let binds = std::iter::once(from.0).chain(chunk.iter().map(|i| i.0));
                tx.execute(&sql, rusqlite::params_from_iter(binds))
                    .map_err(storage_err)?;
            }
        }
        let mut position: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM item_folders WHERE folder_id = ?1",
                [to.0],
                |r| r.get(0),
            )
            .map_err(storage_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO item_folders (item_id, folder_id, position)
                     SELECT id, ?2, ?3 FROM items WHERE id = ?1",
                )
                .map_err(storage_err)?;
            for id in ids {
                let added = stmt
                    .execute(params![id.0, to.0, position])
                    .map_err(storage_err)?;
                position += added as i64;
            }
        }
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        bump_items_modified(&tx, ids, stamp)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        let mut affected = vec![to];
        if let Some(src) = from {
            affected.push(src);
        }
        self.invalidate_folder_covers(&affected);
        self.with_catalog_mut(pre_dv, |cat| {
            if let Some(src) = from.filter(|f| *f != to) {
                cat.remove_from_folder(ids, src);
            }
            cat.add_to_folder(ids, to);
            cat.touch_modified(ids, stamp);
        });
        Ok(())
    }

    // ── Folder delete / move ─────────────────────────────────────────────────────────────

    /// Deletes a folder record and its `item_folders` edges in one transaction. Items are NEVER
    /// deleted: they only lose the edge (and show up as Unsorted when it was their last).
    /// Subfolders are either moved up to the deleted folder's parent ([`FolderDeleteMode::Reparent`])
    /// or removed with it ([`FolderDeleteMode::Cascade`]).
    pub fn delete_folder(
        &self,
        id: FolderId,
        mode: FolderDeleteMode,
    ) -> phoenix_core::Result<FolderDeleteReport> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let mut snapshots = None;
        let deleted = phoenix_db::manage::delete_folder_in_tx(&tx, id, mode, |conn, removed| {
            snapshots = undo_support::snapshot_folders(conn, removed)?;
            Ok(())
        })?;
        let stamp = deleted.stamp;
        tx.commit().map_err(storage_err)?;
        drop(db);

        let report = FolderDeleteReport {
            removed: deleted.removed,
            reparented: deleted.reparented,
            detached_edges: deleted.detached_edges,
            snapshots,
            moved_children: deleted.moved_children,
        };
        let mut names = self.folder_names.lock().unwrap_or_else(|e| e.into_inner());
        for folder in &report.removed {
            names.remove(folder);
        }
        for (kid, new_parent, _) in &report.reparented {
            if let Some(entry) = names.get_mut(kid) {
                entry.1 = *new_parent;
            }
        }
        drop(names);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.delete_folders(&report.removed, &report.reparented, stamp)
        });
        self.invalidate_all_folder_covers();
        Ok(report)
    }

    /// Moves a folder under `new_parent` (`None` = top level), last among its new siblings.
    /// Refuses a move into itself or one of its own descendants.
    pub fn move_folder(
        &self,
        id: FolderId,
        new_parent: Option<FolderId>,
    ) -> phoenix_core::Result<i32> {
        self.move_folder_at(id, new_parent, None)
    }

    /// [`Self::move_folder`] to `sort_order` among the new siblings (`None` = last): Undo puts
    /// a moved folder back where it was.
    pub fn move_folder_at(
        &self,
        id: FolderId,
        new_parent: Option<FolderId>,
        sort_order: Option<i64>,
    ) -> phoenix_core::Result<i32> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let sort_order = phoenix_db::manage::move_folder_in_tx(&tx, id, new_parent, sort_order)?;
        let siblings = super::ordered_siblings(&tx, new_parent)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        if let Some(entry) = self
            .folder_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&id)
        {
            entry.1 = new_parent;
        }
        self.with_catalog_mut(pre_dv, |cat| cat.move_folder(id, new_parent, siblings));
        self.invalidate_all_folder_covers();
        Ok(i32::try_from(sort_order).unwrap_or(i32::MAX))
    }

    // ── Folder cover, description and colour ─────────────────────────────────────────

    /// Pins `item_id` as the cover of `folder_id` (`None` unpins it, so the cover falls back to
    /// the folder's first item). Writes `folders.cover_item_id`, updates the in-memory
    /// [`crate::fast_catalog::FastCatalog`] in place, drops the cached covers of the folder and
    /// its ancestors and resolves them again, which also appends the new mapping to
    /// `folder_covers.idx` (last line wins on the next start).
    pub fn set_folder_cover(
        &self,
        folder_id: FolderId,
        item_id: Option<ItemId>,
    ) -> phoenix_core::Result<()> {
        let (chain, pre_dv) = {
            let mut db = self.lock_writer_ready()?;
            let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
            let conn: &rusqlite::Connection = &tx;
            if !row_exists(conn, "SELECT 1 FROM folders WHERE id = ?1", folder_id.0) {
                return Err(storage_err("folder does not exist"));
            }
            if let Some(item) = item_id
                && !row_exists(
                    conn,
                    "SELECT 1 FROM items WHERE id = ?1 AND trashed_at_ms IS NULL",
                    item.0,
                )
            {
                return Err(storage_err("item does not exist or is trashed"));
            }
            conn.execute(
                "UPDATE folders SET cover_item_id = ?1, modified_at_ms = ?2 WHERE id = ?3",
                params![item_id.map(|i| i.0), now_ms(), folder_id.0],
            )
            .map_err(storage_err)?;
            let chain = folder_and_ancestors(conn, folder_id);
            tx.commit().map_err(storage_err)?;
            (chain, pre_dv)
        };
        self.with_catalog_mut(pre_dv, |cat| cat.set_folder_cover_item(folder_id, item_id));
        self.refresh_folder_covers_and_persist(&chain);
        Ok(())
    }

    /// Sets the description of `folder_id` (blank clears it). Suzaku's database only.
    pub fn update_folder_description(
        &self,
        folder_id: FolderId,
        description: String,
    ) -> phoenix_core::Result<()> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let value = phoenix_db::manage::set_folder_description(&tx, folder_id, &description)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        // Keep the warm catalog (instead of a full rebuild) but refresh the text the
        // folder-description search scope reads.
        self.with_catalog_mut(pre_dv, |cat| {
            cat.set_folder_description(folder_id, value.as_deref())
        });
        Ok(())
    }

    /// Sets (`#RRGGBB`, `#` optional) or clears (`None`) the icon colour of `folder_id`, stored
    /// in `schema_meta` under [`phoenix_db::manage::FOLDER_COLORS_META_KEY`].
    pub fn set_folder_color(
        &self,
        folder_id: FolderId,
        color_hex: Option<String>,
    ) -> phoenix_core::Result<()> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        phoenix_db::manage::set_folder_color(&tx, folder_id, color_hex.as_deref())?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |_| {});
        Ok(())
    }

    /// Every folder icon colour set with [`Self::set_folder_color`], as `#RRGGBB`.
    pub fn folder_colors(&self) -> HashMap<FolderId, String> {
        let db = self.aux();
        read_folder_colors(db.conn())
            .into_iter()
            .filter_map(|(id, color)| Some((FolderId(id.parse().ok()?), normalize_hex(&color)?)))
            .collect()
    }

    /// Sets or clears (`None`) the custom icon of `folder_id`, stored under `"icon"` inside
    /// `folders.eagle_extra_json` without clobbering sibling keys. Returns the updated
    /// `eagle_extra_json` value.
    pub fn set_folder_icon(
        &self,
        folder_id: FolderId,
        icon: Option<String>,
    ) -> phoenix_core::Result<Option<String>> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let updated = phoenix_db::manage::set_folder_icon(&tx, folder_id, icon.as_deref())?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |_| {});
        Ok(updated)
    }

    // ── Tag management ───────────────────────────────────────────────────────────────────

    /// Creates a new tag (optionally nested under `parent_id`).
    pub fn create_tag(
        &self,
        name: &str,
        group_id: Option<TagGroupId>,
        parent_id: Option<TagId>,
    ) -> phoenix_core::Result<phoenix_core::Tag> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let tag = phoenix_db::manage::create_tag(&tx, name, group_id, parent_id)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.create_tag(tag.id, &tag.name, tag.parent_id);
        });
        Ok(tag)
    }

    /// Moves tag `id` under `new_parent` (`None` = root level) and returns its previous parent.
    /// Rejects self-parenting and descendant targets.
    pub fn reparent_tag(
        &self,
        id: TagId,
        new_parent: Option<TagId>,
    ) -> phoenix_core::Result<Option<TagId>> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let old_parent = phoenix_db::manage::reparent_tag(&tx, id, new_parent)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.reparent_tag(id, new_parent);
        });
        Ok(old_parent)
    }

    /// Renames a tag. A name that another tag already uses (compared without case) is refused
    /// with a clear error: use [`Self::merge_tags`] to combine them.
    pub fn rename_tag(&self, id: TagId, new_name: &str) -> phoenix_core::Result<TagRenameOutcome> {
        let new_name = new_name.trim();
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let renamed = phoenix_db::manage::rename_tag(&tx, id, new_name)?;
        let (current, ids) = (renamed.old_name, renamed.holders);
        let mut bumped = None;
        if !ids.is_empty() {
            let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
            let holders: Vec<i64> = ids.iter().map(|i| i64::from(i.0)).collect();
            bump_items_modified(&tx, &ids, stamp)?;
            rebuild_tags_text(&tx, &holders)?;
            bumped = Some(stamp);
        }
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.upsert_tag_name(id, new_name);
            if let Some(stamp) = bumped {
                cat.touch_modified(&ids, stamp);
            }
        });
        Ok(if current.eq_ignore_ascii_case(new_name) {
            TagRenameOutcome::CaseChanged
        } else {
            TagRenameOutcome::Renamed
        })
    }

    /// Folds tag `from` into `into`: every item that carried `from` carries `into` afterwards
    /// (deduplicated; a confirmed assignment always wins over a suggested one), then `from` is
    /// deleted. One transaction, `tags_text` refreshed for every holder.
    pub fn merge_tags(&self, from: TagId, into: TagId) -> phoenix_core::Result<TagMergeReport> {
        if from == into {
            return Err(storage_err("cannot merge a tag into itself"));
        }
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        tag_exists(&tx, from)?;
        tag_exists(&tx, into)?;
        let undo = undo_support::unmerge_plan(&tx, from, into)?;
        let ids = phoenix_db::manage::merge_tag_into(&tx, from, into)?;
        let holders: Vec<i64> = ids.iter().map(|i| i64::from(i.0)).collect();
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        bump_items_modified(&tx, &ids, stamp)?;
        rebuild_tags_text(&tx, &holders)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.merge_tag(from, into);
            cat.touch_modified(&ids, stamp);
        });
        Ok(TagMergeReport {
            items: holders.len(),
            undo,
        })
    }

    /// Deletes a tag and every assignment of it (items stay). Returns how many items carried it.
    pub fn delete_tag(&self, id: TagId) -> phoenix_core::Result<usize> {
        self.delete_tag_for_undo(id).map(|(items, _)| items)
    }

    /// [`Self::delete_tag`] that also returns the tag as it was (for Undo; `None` when it had
    /// too many items to keep). Promotes direct child tags to the deleted tag's former parent so
    /// no subtree is orphaned.
    pub fn delete_tag_for_undo(
        &self,
        id: TagId,
    ) -> phoenix_core::Result<(usize, Option<TagSnapshot>)> {
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        tag_exists(&tx, id)?;
        let snapshot = undo_support::snapshot_tag(&tx, id)?;
        let deleted = phoenix_db::manage::delete_tag(&tx, id)?;
        let ids = deleted.holders;
        let holders: Vec<i64> = ids.iter().map(|i| i64::from(i.0)).collect();
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        bump_items_modified(&tx, &ids, stamp)?;
        rebuild_tags_text(&tx, &holders)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.delete_tag(id, &ids);
            cat.touch_modified(&ids, stamp);
        });
        Ok((ids.len(), snapshot))
    }

    /// Puts `tag` into the tag group named `group` (created when missing) and, when `color_hex`
    /// is given (`#RRGGBB`), sets that group's colour. An empty `group` removes the tag from
    /// its group (it shows under "General").
    pub fn set_tag_group(
        &self,
        tag: TagId,
        group: &str,
        color_hex: Option<&str>,
    ) -> phoenix_core::Result<()> {
        let group = group.trim();
        let color = match color_hex {
            Some(hex) => {
                Some(normalize_hex(hex).ok_or_else(|| storage_err("color must be #RRGGBB"))?)
            }
            None => None,
        };
        let mut db = self.lock_writer_ready()?;
        let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
        tag_exists(&tx, tag)?;
        let group_id: Option<i64> = if group.is_empty() {
            None
        } else {
            let existing: Option<i64> = tx
                .query_row("SELECT id FROM tag_groups WHERE name = ?1", [group], |r| {
                    r.get(0)
                })
                .ok();
            Some(match existing {
                Some(id) => {
                    if let Some(color) = &color {
                        tx.execute(
                            "UPDATE tag_groups SET color_hex = ?1 WHERE id = ?2",
                            params![color, id],
                        )
                        .map_err(storage_err)?;
                    }
                    id
                }
                None => {
                    tx.execute(
                        "INSERT INTO tag_groups (name, color_hex) VALUES (?1, ?2)",
                        params![group, color.as_deref().unwrap_or("#8E8E93")],
                    )
                    .map_err(storage_err)?;
                    tx.last_insert_rowid()
                }
            })
        };
        tx.execute(
            "UPDATE tags SET group_id = ?1 WHERE id = ?2",
            params![group_id, tag.0],
        )
        .map_err(storage_err)?;
        let holders = item_ids_with_tag(&tx, tag)?;
        let ids: Vec<ItemId> = holders.iter().map(|i| ItemId(*i as u32)).collect();
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        bump_items_modified(&tx, &ids, stamp)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.with_catalog_mut(pre_dv, |cat| {
            cat.touch_modified(&ids, stamp);
        });
        Ok(())
    }

    /// `(group name, colour)` of every tag group, for chips in the Tag Browser.
    pub fn tag_group_colors(&self) -> HashMap<String, String> {
        let db = self.aux();
        db.conn()
            .prepare("SELECT name, color_hex FROM tag_groups")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default()
    }

    /// All tag groups in id order.
    pub fn list_tag_groups(&self) -> Vec<TagGroup> {
        let db = self.aux();
        super::read_tag_groups(db.conn())
    }

    /// Creates a tag group with `name` and optional `#RRGGBB` `color_hex`.
    pub fn create_tag_group(
        &self,
        name: &str,
        color_hex: Option<&str>,
    ) -> phoenix_core::Result<TagGroup> {
        let mut db = self.lock_writer_ready()?;
        let (tx, _pre_dv) = self.begin_write(db.conn_mut())?;
        let group = phoenix_db::manage::create_tag_group(&tx, name, color_hex)?;
        tx.commit().map_err(storage_err)?;
        Ok(group)
    }

    /// Renames tag group `id` and optionally updates its colour (`#RRGGBB`).
    pub fn rename_tag_group(
        &self,
        id: TagGroupId,
        new_name: &str,
        color_hex: Option<&str>,
    ) -> phoenix_core::Result<TagGroup> {
        let mut db = self.lock_writer_ready()?;
        let (tx, _pre_dv) = self.begin_write(db.conn_mut())?;
        let group = phoenix_db::manage::rename_tag_group(&tx, id, new_name, color_hex)?;
        tx.commit().map_err(storage_err)?;
        Ok(group)
    }

    /// Deletes tag group `id`, cleanly ungrouping its tags without deleting any tags or items.
    pub fn delete_tag_group(&self, id: TagGroupId) -> phoenix_core::Result<(String, usize)> {
        let mut db = self.lock_writer_ready()?;
        let (tx, _pre_dv) = self.begin_write(db.conn_mut())?;
        let result = phoenix_db::manage::delete_tag_group(&tx, id)?;
        tx.commit().map_err(storage_err)?;
        Ok(result)
    }

    /// The group a tag currently sits in (`None` = no group) and that group's colour.
    pub fn tag_group_of(&self, tag: TagId) -> Option<(String, String)> {
        let db = self.aux();
        db.conn()
            .query_row(
                "SELECT g.name, g.color_hex FROM tags t JOIN tag_groups g ON g.id = t.group_id
                 WHERE t.id = ?1",
                [tag.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()
    }

    // ── Empty Trash ──────────────────────────────────────────────────────────────────────

    /// How many trashed items [`Self::empty_trash`] would delete and how many it would leave
    /// (one read over the trashed rows, through `idx_items_trashed`). Runs on the read
    /// connection; call it off the UI thread.
    pub fn trash_plan(&self) -> phoenix_core::Result<EmptyTrashPlan> {
        let purgeable = phoenix_db::items::PURGEABLE_TRASH_SQL;
        let db = self.aux();
        let mut stmt = db
            .conn()
            .prepare(&format!(
                "SELECT id, CASE WHEN {purgeable} THEN 1 ELSE 0 END
                 FROM items WHERE trashed_at_ms IS NOT NULL"
            ))
            .map_err(storage_err)?;
        let mut plan = EmptyTrashPlan::default();
        let mut rows = stmt.query([]).map_err(storage_err)?;
        while let Some(row) = rows.next().map_err(storage_err)? {
            if row.get::<_, i64>(1).map_err(storage_err)? == 1 {
                plan.purge += 1;
                plan.purge_ids.push(row.get(0).map_err(storage_err)?);
            } else {
                plan.kept += 1;
            }
        }
        Ok(plan)
    }

    /// Permanently deletes every item the user trashed, every item the Eagle sync flagged
    /// missing and every other trashed item except Eagle's own trash that is still in the
    /// Eagle library (see `PURGEABLE_TRASH_SQL`): the database rows (their tag, palette and
    /// folder edges cascade) in one `IMMEDIATE` transaction (retried while a concurrent sync
    /// commit holds the write lock), then — only afterwards — Suzaku's own
    /// `<data_dir>/uploads/<eagle_id>.info` directories of those items.
    ///
    /// SAFETY: a directory is removed only when its canonical path lies strictly inside the
    /// canonical `<data_dir>/uploads` and that uploads directory is NOT inside the adopted Eagle
    /// library; symlinks are never followed or removed. Files of the Eagle `.library`
    /// (`<library_root>/images/...`) are never touched, even when the data directory was placed
    /// inside the library.
    pub fn empty_trash(&self) -> phoenix_core::Result<EmptyTrashReport> {
        self.empty_trash_inner(None)
    }

    /// [`Self::empty_trash`] limited to the ids a confirmation dialog counted (see
    /// [`EmptyTrashPlan::purge_ids`]); an id that was restored since is left alone.
    pub fn empty_trash_of(&self, ids: &[i64]) -> phoenix_core::Result<EmptyTrashReport> {
        self.empty_trash_inner(Some(ids))
    }

    /// One attempt at the delete: `Ok(None)` when another process holds the write lock. The
    /// `self.db` mutex is held only for the attempt, so a UI writer (rating, tags) never waits
    /// for the caller's retry sleep. The attempt itself waits only briefly for the lock.
    fn empty_trash_attempt(
        &self,
        only: Option<&[i64]>,
        report: &mut EmptyTrashReport,
    ) -> phoenix_core::Result<Option<Vec<String>>> {
        let mut db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let conn = db.conn_mut();
        let normal_timeout: u32 = conn
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .unwrap_or(5_000);
        let _ = conn.busy_timeout(EMPTY_TRASH_ATTEMPT_WAIT);
        let result = {
            match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
                Ok(tx) => Self::empty_trash_in_tx(&tx, only, report)
                    .and_then(|ids| tx.commit().map_err(storage_err).map(|()| Some(ids))),
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ErrorCode::DatabaseBusy =>
                {
                    Ok(None)
                }
                Err(e) => Err(storage_err(e)),
            }
        };
        let _ = conn.busy_timeout(std::time::Duration::from_millis(u64::from(normal_timeout)));
        result
    }

    fn empty_trash_in_tx(
        tx: &rusqlite::Transaction<'_>,
        only: Option<&[i64]>,
        report: &mut EmptyTrashReport,
    ) -> phoenix_core::Result<Vec<String>> {
        let purge = phoenix_db::items::purge_trash_in_tx(tx, only)?;
        report.kept_synced = purge.kept_synced;
        report.rows_deleted = purge.rows_deleted;
        Ok(purge.eagle_ids)
    }

    fn empty_trash_inner(&self, only: Option<&[i64]>) -> phoenix_core::Result<EmptyTrashReport> {
        let mut report = EmptyTrashReport::default();
        let started = std::time::Instant::now();
        // Another *process* (the daemon, a CLI) may hold the write lock past the short
        // per-attempt wait: sleep between attempts with the connection mutex released. (The
        // desktop's own Eagle sync shares this connection, so it cannot be the holder.)
        let eagle_ids = loop {
            if let Some(ids) = self.empty_trash_attempt(only, &mut report)? {
                break ids;
            }
            if started.elapsed() >= EMPTY_TRASH_LOCK_WAIT {
                return Err(storage_err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("database is busy: another process holds the write lock".into()),
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        // The sync's id sets still list the deleted rows: have the next pass read them again.
        self.eagle_cache_stale
            .store(true, std::sync::atomic::Ordering::Release);
        self.path_hints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.prune_non_active_siglip2_embeddings();

        let uploads = self.uploads_dir();
        let guard = UploadsGuard::new(&uploads, self.library_root.as_deref());
        for eagle_id in eagle_ids {
            if !super::is_plain_file_name(&eagle_id) {
                continue;
            }
            let info = uploads.join(format!("{eagle_id}.info"));
            match guard.remove_info_dir(&info) {
                RemoveOutcome::Removed => report.files_deleted += 1,
                RemoveOutcome::Skipped => report.files_skipped += 1,
                RemoveOutcome::Absent => {}
            }
        }
        if report.rows_deleted > 0
            && let Ok(db) = self.db.try_lock()
        {
            let _ = phoenix_db::maintenance::incremental_vacuum(
                db.conn(),
                phoenix_db::maintenance::DEFAULT_INCREMENTAL_VACUUM_PAGES,
            );
            let _ = phoenix_db::maintenance::optimize_connection(db.conn());
        }
        Ok(report)
    }
}

/// How long Empty Trash keeps retrying to get the write lock.
const EMPTY_TRASH_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long one attempt waits for the lock while it holds the connection mutex.
const EMPTY_TRASH_ATTEMPT_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// Partial-covering-index query for [`count_all`]: every sub-count runs over its compact
/// partial covering index or `item_folders` PK with zero full-table `SCAN items` and zero
/// active-row correlated `NOT EXISTS` probes.
pub(super) const COUNT_ALL_SQL: &str = "SELECT
    (SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NULL),
    (SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NULL AND favourite != 0),
    (SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NOT NULL),
    (SELECT COUNT(DISTINCT item_id) FROM item_folders),
    (SELECT COUNT(*) FROM items i
     WHERE i.trashed_at_ms IS NOT NULL
       AND EXISTS (SELECT 1 FROM item_folders f WHERE f.item_id = i.id)),
    (SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NULL AND tags_text = '')";

/// Counts for the sidebar using partial covering indexes in a single consistent SQLite snapshot.
pub(super) fn count_all(conn: &rusqlite::Connection) -> LibraryCounts {
    conn.query_row(COUNT_ALL_SQL, [], |r| {
        let total_items = r.get::<_, u32>(0)?;
        let favourites = r.get::<_, u32>(1)?;
        let trash = r.get::<_, u32>(2)?;
        let filed_all = r.get::<_, u32>(3)?;
        let filed_trashed = r.get::<_, u32>(4)?;
        let untagged = r.get::<_, u32>(5)?;
        let filed_active = filed_all.saturating_sub(filed_trashed);
        Ok(LibraryCounts {
            total_items,
            favourites,
            trash,
            unsorted: total_items.saturating_sub(filed_active),
            untagged,
        })
    })
    .unwrap_or(LibraryCounts {
        total_items: 0,
        favourites: 0,
        trash: 0,
        unsorted: 0,
        untagged: 0,
    })
}

/// Counts for the sidebar excluding items belonging to any folder in `excluded_folders`.
pub(super) fn count_all_excluding(
    conn: &rusqlite::Connection,
    excluded_folders: &[FolderId],
) -> LibraryCounts {
    if excluded_folders.is_empty() {
        return count_all(conn);
    }
    let locked_ids: Vec<u32> = excluded_folders.iter().map(|f| f.0).collect();
    let Ok(locked_json) = serde_json::to_string(&locked_ids) else {
        return LibraryCounts {
            total_items: 0,
            favourites: 0,
            trash: 0,
            unsorted: 0,
            untagged: 0,
        };
    };
    const SQL: &str = "WITH locked_folders(id) AS (
            SELECT CAST(value AS INTEGER) FROM json_each(?1)
        ),
        visible AS (
            SELECT i.id, i.favourite, i.trashed_at_ms, i.tags_text
            FROM items i
            WHERE NOT EXISTS (
                SELECT 1 FROM item_folders lif
                WHERE lif.item_id = i.id AND lif.folder_id IN (SELECT id FROM locked_folders)
            )
        )
        SELECT
            (SELECT COUNT(*) FROM visible WHERE trashed_at_ms IS NULL),
            (SELECT COUNT(*) FROM visible WHERE trashed_at_ms IS NULL AND favourite != 0),
            (SELECT COUNT(*) FROM visible WHERE trashed_at_ms IS NOT NULL),
            (SELECT COUNT(*) FROM visible v
             WHERE v.trashed_at_ms IS NULL
               AND NOT EXISTS (SELECT 1 FROM item_folders f WHERE f.item_id = v.id)),
            (SELECT COUNT(*) FROM visible WHERE trashed_at_ms IS NULL AND tags_text = '')";
    conn.query_row(SQL, [locked_json], |r| {
        Ok(LibraryCounts {
            total_items: r.get::<_, u32>(0)?,
            favourites: r.get::<_, u32>(1)?,
            trash: r.get::<_, u32>(2)?,
            unsorted: r.get::<_, u32>(3)?,
            untagged: r.get::<_, u32>(4)?,
        })
    })
    .unwrap_or(LibraryCounts {
        total_items: 0,
        favourites: 0,
        trash: 0,
        unsorted: 0,
        untagged: 0,
    })
}

fn tag_exists(tx: &rusqlite::Transaction<'_>, tag: TagId) -> phoenix_core::Result<()> {
    let exists: bool = tx
        .query_row("SELECT 1 FROM tags WHERE id = ?1", [tag.0], |_| Ok(true))
        .unwrap_or(false);
    if exists {
        Ok(())
    } else {
        Err(storage_err("tag does not exist"))
    }
}

fn insert_tag_rows(
    tx: &rusqlite::Transaction<'_>,
    ids: &[ItemId],
    tag: TagId,
    stamp: i64,
    modified: i64,
) -> phoenix_core::Result<()> {
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT id, ?2, 0, 'user', ?3 FROM items WHERE id = ?1
                 ON CONFLICT(item_id, tag_id)
                 DO UPDATE SET suggested = 0, updated_at_ms = excluded.updated_at_ms",
            )
            .map_err(storage_err)?;
        for id in ids {
            stmt.execute(params![id.0, tag.0, stamp])
                .map_err(storage_err)?;
        }
    }
    bump_items_modified(tx, ids, modified)
}

/// `#RRGGBB` (case-insensitive, a single leading `#` optional) → upper-case `#RRGGBB`.
pub use phoenix_db::manage::normalize_hex;

/// How one `uploads/<id>.info` removal ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoveOutcome {
    Removed,
    /// The directory exists but is not provably Suzaku's own copy: left alone.
    Skipped,
    Absent,
}

/// Decides whether a directory is Suzaku's own upload copy and removes it if so.
struct UploadsGuard {
    /// The canonical uploads directory, or `None` when removal is refused outright.
    uploads: Option<std::path::PathBuf>,
}

impl UploadsGuard {
    fn new(uploads: &Path, library_root: Option<&Path>) -> Self {
        let Ok(canonical) = uploads.canonicalize() else {
            return Self { uploads: None };
        };
        // Refuse everything when the uploads directory sits inside the Eagle library.
        if !phoenix_db::layout::uploads_allowed(&canonical, library_root) {
            return Self { uploads: None };
        }
        Self {
            uploads: Some(canonical),
        }
    }

    fn remove_info_dir(&self, info: &Path) -> RemoveOutcome {
        let Ok(meta) = std::fs::symlink_metadata(info) else {
            return RemoveOutcome::Absent;
        };
        let Some(uploads) = &self.uploads else {
            return RemoveOutcome::Skipped;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return RemoveOutcome::Skipped;
        }
        let Ok(canonical) = info.canonicalize() else {
            return RemoveOutcome::Skipped;
        };
        if canonical == *uploads || !canonical.starts_with(uploads) {
            return RemoveOutcome::Skipped;
        }
        match std::fs::remove_dir_all(&canonical) {
            Ok(()) => RemoveOutcome::Removed,
            Err(_) => RemoveOutcome::Skipped,
        }
    }
}

/// True when `sql` (one `?1` id parameter) returns a row.
fn row_exists(conn: &rusqlite::Connection, sql: &str, id: u32) -> bool {
    conn.query_row(sql, [id], |_| Ok(())).is_ok()
}

/// `folder` followed by its ancestors up to the root (cycle-safe).
fn folder_and_ancestors(conn: &rusqlite::Connection, folder: FolderId) -> Vec<FolderId> {
    let mut chain = vec![folder];
    let mut seen = HashSet::from([folder]);
    let mut current = folder;
    while let Ok(Some(parent)) = conn.query_row(
        "SELECT parent_id FROM folders WHERE id = ?1",
        [current.0],
        |r| r.get::<_, Option<u32>>(0),
    ) {
        let parent = FolderId(parent);
        if !seen.insert(parent) {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::{install_catalog, seed_many_items, seeded_library};
    use crate::library::{LiveQuery, PhoenixDb};
    use phoenix_core::{Filter, SortDir, SortKey};

    fn all_items_query() -> LiveQuery {
        LiveQuery {
            folder: None,
            search: String::new(),
            filter: Filter::default(),
            include_subfolders: true,
            orientation: None,
            color: None,
            untagged_only: false,
            unsorted_only: false,
            trash_view: false,
            sort_key: SortKey::CreatedAt,
            sort_dir: SortDir::Asc,
            extra: Default::default(),
        }
    }

    fn ids(list: &[u32]) -> Vec<ItemId> {
        list.iter().map(|i| ItemId(*i)).collect()
    }

    fn scalar(lib: &LiveLibrary, sql: &str) -> i64 {
        lib.aux()
            .conn()
            .query_row(sql, [], |r| r.get(0))
            .expect("scalar")
    }

    #[test]
    fn empty_trash_retrying_behind_another_writer_never_holds_the_connection_mutex() {
        let (lib, dir) = seeded_library("empty-trash-mutex");
        let lib = std::sync::Arc::new(lib);
        lib.batch_move_to_trash(&ids(&[1, 2]), 5).expect("trash");
        // Another process holds the write lock for a while.
        let other = rusqlite::Connection::open(&lib.db_path).expect("second connection");
        other
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("hold the write lock");
        let worker = {
            let lib = std::sync::Arc::clone(&lib);
            std::thread::spawn(move || lib.empty_trash())
        };
        // While Empty Trash retries, the mutex a UI writer needs stays available: the longest
        // wait for it is one short attempt, never the retry sleeps or the 5 s busy timeout.
        let watch_until = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        let mut waits = Vec::new();
        while std::time::Instant::now() < watch_until {
            let t = std::time::Instant::now();
            drop(lib.db.lock().unwrap_or_else(|e| e.into_inner()));
            waits.push(t.elapsed());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        waits.sort();
        let worst = *waits.last().expect("sampled");
        let median = waits[waits.len() / 2];
        other.execute_batch("COMMIT;").expect("release");
        let report = worker.join().expect("worker").expect("empty trash");
        assert_eq!(report.rows_deleted, 2);
        // Holding the mutex across a retry sleep or the busy timeout would make most samples
        // wait; releasing it between attempts leaves the typical wait tiny. The worst sample
        // only has to stay well below the 5 s busy timeout (scheduler jitter on a loaded
        // machine can stretch a single short attempt).
        assert!(
            median < std::time::Duration::from_millis(60),
            "a UI writer typically waited {median:?} for the connection"
        );
        assert!(
            worst < std::time::Duration::from_millis(2_500),
            "a UI writer waited {worst:?} for the connection"
        );
        // The normal busy timeout is back for everyone else.
        let timeout: i64 = scalar(&lib, "PRAGMA busy_timeout;");
        assert_eq!(timeout, 5_000);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_trash_of_deletes_only_the_counted_ids() {
        let (lib, dir) = seeded_library("empty-trash-counted");
        lib.batch_move_to_trash(&ids(&[1, 2]), 5).expect("trash");
        let plan = lib.trash_plan().expect("plan");
        assert_eq!(plan.purge, 2);
        // Item 3 lands in the trash after the dialog counted; item 1 is restored.
        lib.batch_move_to_trash(&ids(&[3]), 5).expect("trash later");
        lib.restore_from_trash(&ids(&[1])).expect("restore");
        let report = lib.empty_trash_of(&plan.purge_ids).expect("empty");
        assert_eq!(
            report.rows_deleted, 1,
            "only the still-trashed counted item"
        );
        assert_eq!(lib.trashed_ids(), ids(&[3]), "the later one is untouched");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trash_plan_reports_a_failed_count_instead_of_zero() {
        let (lib, dir) = seeded_library("trash-plan-fail");
        lib.exec_sql_for_test("ALTER TABLE items RENAME TO items_moved;");
        assert!(lib.trash_plan().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_snapshot_scan_never_blocks_edits_or_detail_reads() {
        let (lib, dir) = seeded_library("read-conn-scan");
        let lib = std::sync::Arc::new(lib);
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let lib = std::sync::Arc::clone(&lib);
            std::thread::spawn(move || {
                // Stands in for a 1.5 M-row snapshot scan holding the stage-query connection.
                lib.with_query_conn_locked_for_test(|| {
                    held_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                });
            })
        };
        held_rx.recv().unwrap();
        // The scan holds the stage-query connection until `release_tx` fires, so an edit or read
        // that waited for it would wait forever. Run them on their own thread and give them a
        // generous deadline: that turns "blocked" into a clear failure without making a slow,
        // loaded machine one (no tight wall-clock bound on work that is milliseconds alone).
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let worker = {
            let lib = std::sync::Arc::clone(&lib);
            std::thread::spawn(move || {
                lib.set_rating(ItemId(1), 4)
                    .expect("an edit does not wait for the scan");
                let (item, _) = lib
                    .get_item_detail(ItemId(1))
                    .expect("detail")
                    .expect("row");
                assert_eq!(item.rating, 4, "the detail read sees the committed edit");
                assert_eq!(lib.bootstrap().expect("bootstrap").total_items, 7);
                assert_eq!(lib.library_counts().total_items, 7);
                done_tx.send(()).unwrap();
            })
        };
        let finished = done_rx.recv_timeout(std::time::Duration::from_secs(60));
        // Free the holder first so a failure below cannot leave it (and the lock) hanging.
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        if matches!(finished, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            panic!("edits and reads waited for the snapshot scan");
        }
        // Disconnected means the thread panicked: surface its assertion message.
        worker.join().expect("edit/read thread");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_long_edit_never_blocks_snapshots_or_chunk_reads() {
        let (lib, dir) = seeded_library("read-conn-edit");
        let lib = std::sync::Arc::new(lib);
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let lib = std::sync::Arc::clone(&lib);
            std::thread::spawn(move || {
                lib.with_db_locked_for_test(|| {
                    held_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                });
            })
        };
        held_rx.recv().unwrap();
        let snapshot = lib
            .query_snapshot(&all_items_query(), None)
            .expect("snapshot");
        assert_eq!(snapshot.len(), 7);
        let chunk = lib.hydrate_ids(&[1, 2]).expect("chunk");
        assert_eq!(chunk.items.iter().flatten().count(), 2);
        assert!(lib.get_item_detail(ItemId(3)).expect("detail").is_some());
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_connections_are_read_only() {
        let (lib, dir) = seeded_library("read-only");
        let attempt = lib.run_interruptible(|conn| conn.execute("UPDATE items SET rating = 5", []));
        assert!(attempt.is_err(), "the stage-query connection cannot write");
        let attempt = lib.aux().conn().execute("DELETE FROM items", []);
        assert!(attempt.is_err(), "the aux connection cannot write");
        assert_eq!(scalar(&lib, "SELECT COUNT(*) FROM items"), 7);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn batched_flag_edits_cover_every_chunk_and_keep_per_item_values() {
        let (lib, dir) = seeded_library("batched");
        seed_many_items(&lib, 1_200);
        let all: Vec<ItemId> = (1_000..2_200).map(ItemId).collect();
        lib.batch_set_seen(&all, true).expect("seen");
        lib.batch_set_rating(&all, 3).expect("rating");
        lib.batch_set_favourite(&all, true).expect("fav");
        assert_eq!(
            scalar(
                &lib,
                "SELECT COUNT(*) FROM items WHERE id >= 1000 AND seen = 1 AND rating = 3 AND favourite = 1"
            ),
            1_200,
            "all 1,200 rows were updated across three IN-chunks"
        );
        // One stamp for the whole batch (one transaction), and the untouched rows keep theirs.
        assert_eq!(
            scalar(
                &lib,
                "SELECT COUNT(DISTINCT modified_at_ms) FROM items WHERE id >= 1000 AND favourite = 1"
            ),
            1
        );
        assert_eq!(
            scalar(
                &lib,
                "SELECT COUNT(*) FROM items WHERE id < 1000 AND favourite = 1"
            ),
            0
        );

        // Per-item values (Undo): distinct ratings in one transaction.
        let pairs: Vec<(ItemId, u8)> = (0..600)
            .map(|i| (ItemId(1_000 + i), (i % 6) as u8))
            .collect();
        lib.set_ratings(&pairs).expect("per-item ratings");
        let states = lib.item_edit_states(&all[..600]);
        for (id, rating) in &pairs {
            assert_eq!(states[id].rating, *rating);
        }
        lib.batch_set_seen(&all, false).expect("unseen");
        assert_eq!(
            scalar(
                &lib,
                "SELECT COUNT(*) FROM items WHERE id >= 1000 AND seen = 1"
            ),
            0
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn warm_folder_tag_and_trash_edits_match_rebuilt_catalog() {
        let (lib, dir) = seeded_library("warm-management");
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute_batch(
                "INSERT INTO tags(id,name) VALUES (1,'one'),(2,'two');
             INSERT INTO item_tags(item_id,tag_id,suggested,source,updated_at_ms)
             VALUES (1,1,0,'user',1),(1,2,1,'test',1),(2,1,1,'test',1),
                    (2,2,0,'user',1),(3,1,1,'test',1),(4,2,1,'test',1);
             UPDATE items SET tags_text='one two' WHERE id IN (1,2);
             UPDATE items SET tags_text='one' WHERE id=3;
             UPDATE items SET trashed_at_ms=1 WHERE id IN (1,3);",
            )
            .unwrap();
        install_catalog(&lib);
        let check = |step: &str| {
            let cold =
                crate::fast_catalog::FastCatalog::build_from_conn(lib.db.lock().unwrap().conn())
                    .unwrap();
            lib.with_fresh_catalog(|warm| {
                assert_eq!(warm.active, cold.active, "{step}");
                assert_eq!(warm.trashed, cold.trashed, "{step}");
                assert_eq!(warm.unsorted, cold.unsorted, "{step}");
                assert_eq!(warm.untagged, cold.untagged, "{step}");
                assert_eq!(warm.modified_at_ms, cold.modified_at_ms, "{step}");
                assert_eq!(warm.by_modified_desc, cold.by_modified_desc, "{step}");
                assert_eq!(warm.folder_parents, cold.folder_parents, "{step}");
                assert_eq!(warm.folder_children, cold.folder_children, "{step}");
                assert_eq!(warm.folder_cover_item, cold.folder_cover_item, "{step}");
                assert_eq!(warm.tag_names, cold.tag_names, "{step}");
                let names =
                    |rows: &[(FolderId, String)]| rows.iter().cloned().collect::<HashMap<_, _>>();
                assert_eq!(
                    names(&warm.folder_names),
                    names(&cold.folder_names),
                    "{step}"
                );
                for id in [TagId(1), TagId(2)] {
                    assert_eq!(warm.by_tag.get(&id), cold.by_tag.get(&id), "{step}");
                    assert_eq!(
                        warm.by_suggested_tag.get(&id),
                        cold.by_suggested_tag.get(&id),
                        "{step}"
                    );
                }
                for id in (1..=10).map(FolderId) {
                    for (a, b) in [
                        (&warm.by_folder_direct, &cold.by_folder_direct),
                        (&warm.by_folder_recursive, &cold.by_folder_recursive),
                    ] {
                        assert_eq!(
                            a.get(&id).cloned().unwrap_or_default(),
                            b.get(&id).cloned().unwrap_or_default(),
                            "{step} {id:?}"
                        );
                    }
                }
            })
            .unwrap_or_else(|| panic!("catalog stale after {step}"));
        };
        assert_eq!(lib.restore_all_from_trash().unwrap(), ids(&[1, 3]));
        check("restore");
        lib.move_items_to_folder(&ids(&[6]), Some(FolderId(8)), FolderId(1))
            .unwrap();
        check("move one of two sibling memberships");
        lib.move_items_to_folder(&ids(&[6]), Some(FolderId(1)), FolderId(1))
            .unwrap();
        check("same folder");
        lib.set_tag_group(TagId(1), "group", None).unwrap();
        check("tag group");
        lib.merge_tags(TagId(1), TagId(2)).unwrap();
        check("merge with suggestions");
        lib.delete_tag(TagId(2)).unwrap();
        check("delete tag");
        let folder = lib.create_folder("New", Some(FolderId(2))).unwrap().id;
        check("new folder");
        lib.toggle_folder_pinned(folder, true).unwrap();
        check("pin");
        lib.rename_folder(FolderId(8), "Älbum").unwrap();
        check("rename and reorder");
        lib.move_folder_at(FolderId(6), Some(FolderId(2)), Some(0))
            .unwrap();
        check("move subtree");
        lib.delete_folder(FolderId(2), FolderDeleteMode::Reparent)
            .unwrap();
        check("reparent");
        lib.delete_folder(FolderId(6), FolderDeleteMode::Cascade)
            .unwrap();
        check("cascade");
        let other = rusqlite::Connection::open(&lib.db_path).unwrap();
        other
            .execute("UPDATE items SET rating=5 WHERE id=1", [])
            .unwrap();
        lib.rename_folder(FolderId(1), "Edited").unwrap();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_none(),
            "foreign change must force a rebuild"
        );
        drop(other);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn batched_trash_restore_and_membership_edits_are_single_statements() {
        let (lib, dir) = seeded_library("batched-trash");
        lib.batch_move_to_trash(&ids(&[1, 2, 3]), 99)
            .expect("trash");
        assert_eq!(lib.trashed_ids(), ids(&[1, 2, 3]));
        assert_eq!(lib.library_counts().trash, 3);
        lib.restore_from_trash(&ids(&[2])).expect("restore one");
        assert_eq!(lib.trashed_ids(), ids(&[1, 3]));
        assert_eq!(
            lib.restore_all_from_trash().expect("restore all"),
            ids(&[1, 3])
        );
        assert!(lib.trashed_ids().is_empty());

        // Tag edits are one transaction and keep `tags_text` (Untagged / FTS) in step.
        let tag = lib
            .batch_add_tag(&ids(&[1, 2, 3, 4]), "maid", 5)
            .expect("tag");
        assert_eq!(
            lib.library_counts().untagged,
            3,
            "items 5, 6, 7 are still untagged"
        );
        assert_eq!(
            lib.items_with_tag(&ids(&[1, 2, 5]), tag),
            ids(&[1, 2]).into_iter().collect()
        );
        lib.batch_remove_tag(&ids(&[1, 2]), tag).expect("untag");
        assert_eq!(lib.library_counts().untagged, 5);

        // Move between folders is remove + add in one transaction.
        lib.move_items_to_folder(&ids(&[6]), Some(FolderId(8)), FolderId(1))
            .expect("move");
        assert!(lib.items_in_folder(&ids(&[6]), FolderId(8)).is_empty());
        assert!(
            lib.items_in_folder(&ids(&[6]), FolderId(1))
                .contains(&ItemId(6))
        );
        assert!(
            lib.items_in_folder(&ids(&[6]), FolderId(9))
                .contains(&ItemId(6)),
            "other folders are kept"
        );
        assert!(
            lib.move_items_to_folder(&ids(&[6]), Some(FolderId(1)), FolderId(404))
                .is_err()
        );
        assert!(
            lib.items_in_folder(&ids(&[6]), FolderId(1))
                .contains(&ItemId(6)),
            "a failed move changes nothing"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deleting_a_folder_keeps_every_item_and_reparents_or_cascades() {
        // Reparent: Sib2 (9) holds items 6 and 7; delete A (2), whose children are 3, 8, 9.
        let (lib, dir) = seeded_library("folder-delete");
        lib.bootstrap().expect("bootstrap fills the name cache");
        let report = lib
            .delete_folder(FolderId(2), FolderDeleteMode::Reparent)
            .expect("delete");
        assert_eq!(report.removed, vec![FolderId(2)]);
        assert_eq!(
            report
                .reparented
                .iter()
                .map(|(f, p, _)| (f.0, p.map(|p| p.0)))
                .collect::<Vec<_>>(),
            vec![(3, Some(1)), (8, Some(1)), (9, Some(1))],
            "children move up to Root, in their old order"
        );
        assert_eq!(report.detached_edges, 0, "A held no direct items");
        assert_eq!(
            scalar(&lib, "SELECT COUNT(*) FROM items"),
            7,
            "no item is ever deleted"
        );
        assert_eq!(scalar(&lib, "SELECT COUNT(*) FROM folders WHERE id = 2"), 0);
        assert_eq!(
            scalar(&lib, "SELECT parent_id FROM folders WHERE id = 8"),
            1
        );
        assert_eq!(lib.folder_path_label(FolderId(8)), "Root / Sib1");

        // Deleting a folder that holds items removes only the edges; the items become Unsorted.
        let report = lib
            .delete_folder(FolderId(8), FolderDeleteMode::Reparent)
            .expect("delete Sib1");
        assert_eq!(report.detached_edges, 1);
        assert_eq!(
            scalar(&lib, "SELECT COUNT(*) FROM item_folders WHERE item_id = 6"),
            1,
            "item 6 is still in Sib2"
        );

        // Cascade removes the subtree and its edges, never an item.
        let report = lib
            .delete_folder(FolderId(3), FolderDeleteMode::Cascade)
            .expect("cascade");
        let removed: Vec<u32> = report.removed.iter().map(|f| f.0).collect();
        assert_eq!(removed.len(), 5, "B, C, D, E, F: {removed:?}");
        assert_eq!(scalar(&lib, "SELECT COUNT(*) FROM items"), 7);
        assert_eq!(
            scalar(
                &lib,
                "SELECT COUNT(*) FROM item_folders WHERE folder_id IN (3,4,5,6,7)"
            ),
            0
        );
        assert_eq!(
            lib.library_counts().unsorted,
            4,
            "items 2, 3, 4, 5 lost their only folder"
        );
        assert!(
            lib.delete_folder(FolderId(404), FolderDeleteMode::Reparent)
                .is_err()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn moving_a_folder_refuses_cycles_and_appends_among_siblings() {
        let (lib, dir) = seeded_library("folder-move");
        lib.bootstrap().expect("bootstrap");
        assert!(
            lib.move_folder(FolderId(2), Some(FolderId(2))).is_err(),
            "into itself"
        );
        assert!(
            lib.move_folder(FolderId(2), Some(FolderId(7))).is_err(),
            "into its own descendant"
        );
        assert!(
            lib.move_folder(FolderId(2), Some(FolderId(404))).is_err(),
            "missing target"
        );
        assert_eq!(
            scalar(&lib, "SELECT parent_id FROM folders WHERE id = 2"),
            1,
            "refusals change nothing"
        );
        let order = lib
            .move_folder(FolderId(9), Some(FolderId(8)))
            .expect("move Sib2 under Sib1");
        assert_eq!(order, 0, "first child of Sib1");
        assert_eq!(lib.folder_path_label(FolderId(9)), "Root / A / Sib1 / Sib2");
        lib.move_folder(FolderId(9), None)
            .expect("to the top level");
        assert_eq!(lib.folder_path_label(FolderId(9)), "Sib2");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tags_rename_merge_delete_and_group_keep_tags_text_in_step() {
        let (lib, dir) = seeded_library("tags");
        let maid = lib
            .batch_add_tag(&ids(&[1, 2, 3]), "maid", 10)
            .expect("maid");
        let cat = lib.batch_add_tag(&ids(&[3, 4]), "cat", 11).expect("cat");

        assert_eq!(
            lib.rename_tag(maid, "Maid Cafe").expect("rename"),
            TagRenameOutcome::Renamed
        );
        let text = |id: u32| -> String {
            lib.aux()
                .conn()
                .query_row("SELECT tags_text FROM items WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .expect("text")
        };
        assert_eq!(text(1), "Maid Cafe");
        assert_eq!(text(3), "Maid Cafe cat");
        let err = lib.rename_tag(cat, "maid cafe").expect_err("name clash");
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(
            lib.rename_tag(maid, "maid cafe").expect("case only"),
            TagRenameOutcome::CaseChanged
        );
        assert!(lib.rename_tag(maid, "  ").is_err());

        // Merge: item 3 has both (deduped), a suggested copy loses to a confirmed one.
        {
            let mut db = lib.db.lock().unwrap();
            let tx = db.conn_mut().transaction().unwrap();
            tx.execute("UPDATE item_tags SET suggested = 1, source = 'ai' WHERE item_id = 3 AND tag_id = ?1", [maid.0]).unwrap();
            tx.commit().unwrap();
        }
        let merged = lib.merge_tags(maid, cat).expect("merge");
        assert_eq!(merged.items, 3);
        assert_eq!(
            scalar(&lib, "SELECT COUNT(*) FROM tags WHERE name LIKE 'maid%'"),
            0,
            "the merged tag is gone"
        );
        assert_eq!(
            scalar(
                &lib,
                &format!("SELECT COUNT(*) FROM item_tags WHERE tag_id = {}", cat.0)
            ),
            4,
            "items 1, 2, 3, 4 carry cat once each"
        );
        assert_eq!(
            scalar(
                &lib,
                &format!(
                    "SELECT suggested FROM item_tags WHERE item_id = 3 AND tag_id = {}",
                    cat.0
                )
            ),
            0,
            "the confirmed assignment wins over the suggested one"
        );
        assert_eq!(text(1), "cat");
        assert!(lib.merge_tags(cat, cat).is_err());
        assert!(lib.merge_tags(TagId(9_999), cat).is_err());

        // Group + colour.
        lib.set_tag_group(cat, "Animals", Some("#33aa55"))
            .expect("group");
        assert_eq!(
            lib.tag_group_of(cat),
            Some(("Animals".to_string(), "#33AA55".to_string()))
        );
        assert_eq!(
            lib.tag_group_colors().get("Animals").map(String::as_str),
            Some("#33AA55")
        );
        lib.set_tag_group(cat, "Animals", Some("#112233"))
            .expect("recolour the existing group");
        assert_eq!(
            lib.tag_group_colors().get("Animals").map(String::as_str),
            Some("#112233")
        );
        assert!(lib.set_tag_group(cat, "Animals", Some("green")).is_err());
        lib.set_tag_group(cat, "", None).expect("ungroup");
        assert_eq!(lib.tag_group_of(cat), None);

        // Delete: assignments go, items stay, Untagged follows.
        assert_eq!(lib.delete_tag(cat).expect("delete"), 4);
        assert_eq!(scalar(&lib, "SELECT COUNT(*) FROM items"), 7);
        assert_eq!(lib.library_counts().untagged, 7);
        assert!(lib.delete_tag(cat).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn insert_upload_item(lib: &LiveLibrary, id: u32, eagle_id: &str) {
        let uploads = lib.uploads_dir();
        let info = uploads.join(format!("{eagle_id}.info"));
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("own.png"), b"mine").unwrap();
        let db = lib.db.lock().unwrap();
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, 'own', 'png', 'image', 1, 1)",
                params![id, eagle_id],
            )
            .unwrap();
    }

    #[test]
    fn empty_trash_deletes_rows_and_own_uploads_but_never_eagle_library_files() {
        let (lib, dir) = seeded_library("empty-trash");
        // An Eagle file under the read-only library, and Suzaku's own upload.
        let eagle_info = dir.join("Seed.library/images/EAGLE00000001.info");
        std::fs::create_dir_all(&eagle_info).unwrap();
        std::fs::write(eagle_info.join("item1.jpg"), b"precious").unwrap();
        insert_upload_item(&lib, 50, "SZOWNUPLOAD01");
        insert_upload_item(&lib, 51, "SZKEEPUPLOAD1");

        lib.batch_move_to_trash(&ids(&[1, 50]), 7).expect("trash");
        let report = lib.empty_trash().expect("empty");
        assert_eq!(report.rows_deleted, 2);
        assert_eq!(
            report.files_deleted, 1,
            "only the Suzaku-owned upload directory"
        );
        assert_eq!(report.files_skipped, 0);
        assert!(
            eagle_info.join("item1.jpg").is_file(),
            "an Eagle library file must survive"
        );
        assert!(!lib.uploads_dir().join("SZOWNUPLOAD01.info").exists());
        assert!(
            lib.uploads_dir().join("SZKEEPUPLOAD1.info").is_dir(),
            "live items keep their files"
        );
        assert_eq!(
            scalar(&lib, "SELECT COUNT(*) FROM items WHERE id IN (1, 50)"),
            0
        );
        assert_eq!(
            scalar(&lib, "SELECT COUNT(*) FROM items"),
            7,
            "6 seeded + 1 live upload"
        );
        assert_eq!(
            scalar(&lib, "SELECT COUNT(*) FROM item_folders WHERE item_id = 1"),
            0,
            "edges cascade"
        );
        assert_eq!(lib.library_counts().trash, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn empty_trash_never_follows_a_symlink_out_of_uploads() {
        let (lib, dir) = seeded_library("empty-trash-symlink");
        let victim = dir.join("Seed.library/images/EAGLE00000002.info");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("item2.jpg"), b"precious").unwrap();
        std::fs::create_dir_all(lib.uploads_dir()).unwrap();
        std::os::unix::fs::symlink(&victim, lib.uploads_dir().join("SZLINKED00001.info")).unwrap();
        {
            let db = lib.db.lock().unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, trashed_at_ms)
                     VALUES (60, 'SZLINKED00001', 'x', 'jpg', 'image', 1, 1, 5)",
                    [],
                )
                .unwrap();
        }
        let report = lib.empty_trash().expect("empty");
        assert_eq!(report.rows_deleted, 1);
        assert_eq!((report.files_deleted, report.files_skipped), (0, 1));
        assert!(
            victim.join("item2.jpg").is_file(),
            "the symlink target must survive"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_trash_refuses_every_file_when_uploads_sit_inside_the_eagle_library() {
        let dir = std::env::temp_dir().join(format!(
            "suzaku-trash-inside-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("Inside.library");
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db_path = data.join("phoenix.db");
        {
            let db = PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [root.to_string_lossy().as_ref()],
                )
                .unwrap();
        }
        let lib = LiveLibrary::open(&db_path).unwrap();
        insert_upload_item(&lib, 1, "SZINSIDELIB01");
        lib.batch_move_to_trash(&ids(&[1]), 3).unwrap();
        let report = lib.empty_trash().expect("empty");
        assert_eq!(
            (
                report.rows_deleted,
                report.files_deleted,
                report.files_skipped
            ),
            (1, 0, 1)
        );
        assert!(data.join("uploads/SZINSIDELIB01.info/own.png").is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Writes a `<name>_thumbnail.png` for a seeded item so covers resolve on disk.
    fn thumb_on_disk(lib: &LiveLibrary, id: u32) {
        let root = lib.library_root.clone().unwrap();
        let info = root.join("images").join(format!("EAGLE{id:08}.info"));
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join(format!("item{id}_thumbnail.png")), b"x").unwrap();
    }

    fn pinned_cover(lib: &LiveLibrary, folder: u32) -> Option<u32> {
        lib.db
            .lock()
            .unwrap()
            .conn()
            .query_row(
                "SELECT cover_item_id FROM folders WHERE id = ?1",
                [folder],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn set_folder_cover_pins_persists_updates_the_catalog_and_re_resolves_covers() {
        let (mut lib, dir) = seeded_library("folder-cover");
        for id in [3, 4, 5] {
            thumb_on_disk(&lib, id);
        }
        install_catalog(&lib);
        // Folder 6 (E) holds items 3 and 4 directly; its default cover is item 3.
        let before = lib.folder_covers_batch(&[FolderId(6), FolderId(5)]);
        assert!(
            before[&FolderId(6)]
                .to_string_lossy()
                .contains("EAGLE00000003")
        );

        lib.set_folder_cover(FolderId(6), Some(ItemId(4))).unwrap();
        assert_eq!(pinned_cover(&lib, 6), Some(4));
        assert!(
            lib.with_fresh_catalog(|cat| cat.folder_cover_item.get(&FolderId(6)).copied())
                .expect("catalog stays warm")
                == Some(4)
        );
        let covers = lib.cached_folder_covers(&[FolderId(6), FolderId(5)]);
        assert!(
            covers[&FolderId(6)]
                .to_string_lossy()
                .contains("EAGLE00000004"),
            "pinned item is the new cover: {covers:?}"
        );
        assert!(
            covers[&FolderId(5)]
                .to_string_lossy()
                .contains("EAGLE00000004"),
            "the ancestor borrowing E's cover follows the pin"
        );
        assert!(
            lib.folder_cover_path(FolderId(6))
                .unwrap()
                .to_string_lossy()
                .contains("EAGLE00000004"),
            "SQL resolution agrees"
        );

        // An item from elsewhere can be pinned too; unpinning falls back to the first item.
        lib.set_folder_cover(FolderId(6), Some(ItemId(5))).unwrap();
        assert!(
            lib.cached_folder_covers(&[FolderId(6)])[&FolderId(6)]
                .to_string_lossy()
                .contains("EAGLE00000005")
        );
        lib.set_folder_cover(FolderId(6), None).unwrap();
        assert_eq!(pinned_cover(&lib, 6), None);
        assert!(
            lib.cached_folder_covers(&[FolderId(6)])[&FolderId(6)]
                .to_string_lossy()
                .contains("EAGLE00000003")
        );

        assert!(
            lib.set_folder_cover(FolderId(999), Some(ItemId(3)))
                .is_err()
        );
        assert!(
            lib.set_folder_cover(FolderId(6), Some(ItemId(999)))
                .is_err()
        );
        // Pinning a trashed item is refused.
        lib.batch_move_to_trash(&[ItemId(5)], now_ms()).unwrap();
        assert!(lib.set_folder_cover(FolderId(6), Some(ItemId(5))).is_err());
        lib.restore_from_trash(&[ItemId(5)]).unwrap();

        // Warm resolved_thumbs must not prevent set_folder_cover from persisting updates
        // (including unpinning) into resolved_folder_covers and folder_covers.idx.
        let fc_path = dir.join("folder_covers.idx");
        lib.folder_cover_index_path = Some(fc_path.clone());
        lib.set_folder_cover(FolderId(6), Some(ItemId(5))).unwrap();
        assert_eq!(
            crate::fast_tile_cache::load_folder_cover_index(&fc_path)
                .get(&FolderId(6))
                .map(|(iid, _)| *iid),
            Some(ItemId(5))
        );
        // Ensure ItemId(3) is already in resolved_thumbs before unpinning FolderId(6).
        let _ = lib.resolve_thumb_for_item(ItemId(3));
        lib.set_folder_cover(FolderId(6), None).unwrap();
        assert_eq!(
            crate::fast_tile_cache::load_folder_cover_index(&fc_path)
                .get(&FolderId(6))
                .map(|(iid, _)| *iid),
            Some(ItemId(3)),
            "unpinning persists the fallback cover into folder_covers.idx even when thumbs are warm"
        );

        // Unpinning a folder with no items removes its stale entry from folder_covers.idx.
        let empty_folder = lib.create_folder("EmptyCover", None).unwrap();
        lib.set_folder_cover(empty_folder.id, Some(ItemId(5)))
            .unwrap();
        assert!(
            crate::fast_tile_cache::load_folder_cover_index(&fc_path)
                .contains_key(&empty_folder.id)
        );
        lib.set_folder_cover(empty_folder.id, None).unwrap();
        assert!(
            !crate::fast_tile_cache::load_folder_cover_index(&fc_path)
                .contains_key(&empty_folder.id),
            "unpinning an empty folder clears its stale cover from folder_covers.idx"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every edit that bumps `items.modified_at_ms` in SQL must bump it in the warm catalog
    /// too, or the Date Modified filter / sort answers differently depending on which path ran.
    #[test]
    fn date_modified_in_the_catalog_follows_every_sql_bump() {
        use crate::filters::{ExtraQuery, TimeFilter, TimePreset};
        let (lib, dir) = seeded_library("modified-agree");
        install_catalog(&lib);
        // Seeded items are modified at 1..=7 ms; any real edit stamps "now".
        let edited_since = |lib: &LiveLibrary| {
            let query = LiveQuery {
                sort_key: SortKey::ModifiedAt,
                sort_dir: SortDir::Desc,
                extra: ExtraQuery {
                    modified: Some(TimeFilter {
                        preset: TimePreset::Custom,
                        from_ms: Some(1_000),
                        to_ms: None,
                    }),
                    ..ExtraQuery::default()
                },
                ..all_items_query()
            };
            let warm = lib.query_snapshot_arc(&query, None).unwrap().ids.to_vec();
            let kept = lib.catalog.write().unwrap().take();
            let sql = lib.query_snapshot_arc(&query, None).unwrap().ids.to_vec();
            *lib.catalog.write().unwrap() = kept;
            assert_eq!(warm, sql, "catalog and SQL agree on Date Modified");
            let mut sorted = warm;
            sorted.sort_unstable();
            sorted
        };
        let ids = |raw: &[u32]| raw.iter().map(|i| ItemId(*i)).collect::<Vec<_>>();
        assert!(edited_since(&lib).is_empty());

        lib.batch_set_favourite(&ids(&[1]), true).unwrap();
        assert_eq!(edited_since(&lib), vec![1], "favourite");
        lib.batch_set_seen(&ids(&[2]), true).unwrap();
        assert_eq!(edited_since(&lib), vec![1, 2], "seen");
        lib.batch_move_to_trash(&ids(&[3]), 5_000).unwrap();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_some(),
            "catalog stayed warm"
        );
        let mut after_trash = edited_since(&lib);
        after_trash.retain(|i| *i != 3);
        assert_eq!(
            after_trash,
            vec![1, 2],
            "trash (item 3 is hidden from the active view)"
        );
        let tag = lib.batch_add_tag(&ids(&[4]), "Kyoto", 9_000).unwrap();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_some(),
            "catalog stayed warm"
        );
        assert_eq!(edited_since(&lib), vec![1, 2, 4], "add tag");
        lib.batch_set_rating(&ids(&[5]), 2).unwrap();
        assert_eq!(edited_since(&lib), vec![1, 2, 4, 5], "rating");
        lib.batch_remove_tag(&ids(&[4]), tag).unwrap();
        assert_eq!(edited_since(&lib), vec![1, 2, 4, 5], "remove tag");
        lib.move_items_to_folder(&ids(&[6]), None, FolderId(3))
            .unwrap();
        assert_eq!(
            edited_since(&lib),
            vec![1, 2, 4, 5, 6],
            "filed into a folder"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn folder_description_search_follows_an_edit_without_a_catalog_rebuild() {
        use crate::filters::{ExtraQuery, SearchScope};
        let (lib, dir) = seeded_library("folder-desc-search");
        install_catalog(&lib);
        let only_descriptions = SearchScope {
            name: false,
            tags: false,
            url: false,
            notes: false,
            folder_description: true,
            ..SearchScope::default()
        };
        let search = |lib: &LiveLibrary, text: &str| {
            let query = LiveQuery {
                search: text.to_string(),
                extra: ExtraQuery {
                    scope: only_descriptions,
                    ..ExtraQuery::default()
                },
                ..all_items_query()
            };
            let mut ids = lib.query_snapshot_arc(&query, None).unwrap().ids.to_vec();
            ids.sort_unstable();
            ids
        };
        // The same search through SQL only, for the reference answer.
        let via_sql = |lib: &LiveLibrary, text: &str| {
            let kept = lib.catalog.write().unwrap().take();
            let ids = search(lib, text);
            *lib.catalog.write().unwrap() = kept;
            ids
        };
        assert!(search(&lib, "comiket").is_empty(), "no description yet");

        lib.update_folder_description(FolderId(3), "Shot at Comiket".into())
            .unwrap();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_some(),
            "the edit kept the catalog warm"
        );
        let hits = search(&lib, "comiket");
        assert!(!hits.is_empty(), "the new description is searchable in RAM");
        assert_eq!(hits, via_sql(&lib, "comiket"), "RAM and SQL agree");

        lib.update_folder_description(FolderId(3), "Kyoto trip".into())
            .unwrap();
        assert!(
            search(&lib, "comiket").is_empty(),
            "the old text is gone from RAM"
        );
        assert_eq!(search(&lib, "kyoto"), hits);
        assert_eq!(search(&lib, "kyoto"), via_sql(&lib, "kyoto"));

        lib.update_folder_description(FolderId(3), "  ".into())
            .unwrap();
        assert!(
            search(&lib, "kyoto").is_empty(),
            "a cleared description stops matching"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn folder_description_and_color_persist_and_validate() {
        let (lib, dir) = seeded_library("folder-meta");
        install_catalog(&lib);
        lib.update_folder_description(FolderId(3), "  Shot at Comiket  ".into())
            .unwrap();
        let description = |lib: &LiveLibrary| {
            lib.bootstrap()
                .unwrap()
                .folders
                .into_iter()
                .find(|f| f.id == FolderId(3))
                .unwrap()
                .description
        };
        assert_eq!(description(&lib).as_deref(), Some("Shot at Comiket"));
        assert!(
            lib.with_fresh_catalog(|_| ()).is_some(),
            "metadata edits keep the catalog warm"
        );
        lib.update_folder_description(FolderId(3), "   ".into())
            .unwrap();
        assert_eq!(description(&lib), None, "blank clears");
        assert!(
            lib.update_folder_description(FolderId(999), "x".into())
                .is_err()
        );

        lib.set_folder_color(FolderId(3), Some("ff8800".into()))
            .unwrap();
        lib.set_folder_color(FolderId(4), Some("#00AA11".into()))
            .unwrap();
        assert_eq!(
            lib.folder_colors(),
            HashMap::from([
                (FolderId(3), "#FF8800".to_string()),
                (FolderId(4), "#00AA11".to_string())
            ])
        );
        assert!(
            lib.set_folder_color(FolderId(3), Some("orange".into()))
                .is_err()
        );
        assert!(
            lib.set_folder_color(FolderId(3), Some("###FF00AA".into()))
                .is_err(),
            "multiple leading # characters are rejected"
        );
        assert!(
            lib.set_folder_color(FolderId(999), Some("#000000".into()))
                .is_err()
        );
        lib.set_folder_color(FolderId(4), None).unwrap();
        assert_eq!(lib.folder_colors().len(), 1);

        // Survives reopening the database.
        let db_path = lib.db_path.clone();
        drop(lib);
        let lib = LiveLibrary::open(&db_path).unwrap();
        assert_eq!(
            lib.folder_colors().get(&FolderId(3)).map(String::as_str),
            Some("#FF8800")
        );

        // Deleting a folder drops its colour so a reused id starts clean.
        lib.delete_folder(FolderId(3), FolderDeleteMode::Cascade)
            .unwrap();
        assert!(lib.folder_colors().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
