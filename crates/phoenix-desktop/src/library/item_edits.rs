//! Non-destructive image edits of live-library items (`item_edits` table): orientation and crop.
//! Reads and writes only Suzaku's own SQLite database; an adopted Eagle library's files are
//! never touched, and the edit is applied whenever the picture is decoded.

use std::collections::HashMap;

use phoenix_core::{ItemEdit, ItemId};

use super::{LiveLibrary, now_ms, storage_err};

impl LiveLibrary {
    /// Every stored edit. The table is sparse (only edited items), so this is a tiny query even
    /// for a 1.5M-item library; it runs once when a library is attached.
    ///
    /// A failed read is an error, never "no edits": callers must not treat it as an empty table,
    /// or the next click would overwrite real edits and a Files export would ship originals.
    pub fn load_item_edits(&self) -> phoenix_core::Result<HashMap<ItemId, ItemEdit>> {
        let db = self.aux();
        phoenix_db::edits::all_item_edits(db.conn())
    }

    /// The stored edit of `id` (`Ok(None)` when it has none, an error when the read failed).
    pub fn item_edit(&self, id: ItemId) -> phoenix_core::Result<Option<ItemEdit>> {
        let db = self.aux();
        phoenix_db::edits::get_item_edit(db.conn(), id)
    }

    /// Stores `edit` for `id` (`None` or an identity edit removes it). The write leaves the
    /// in-memory catalog valid: edits never change what the catalog indexes, so the catalog is
    /// re-stamped instead of being rebuilt for a 1.5M-row library after every click.
    pub fn set_item_edit(&self, id: ItemId, edit: Option<ItemEdit>) -> phoenix_core::Result<()> {
        let pre_dv = {
            let mut db = self.lock_writer_ready()?;
            // Read after SQLite's write lock is held: a commit by another connection that
            // landed before it must not be folded into our own re-stamp.
            let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
            let result = match edit {
                Some(edit) => phoenix_db::edits::set_item_edit(&tx, id, edit, now_ms()),
                None => phoenix_db::edits::clear_item_edit(&tx, id),
            };
            result.map_err(storage_err)?;
            tx.commit().map_err(storage_err)?;
            pre_dv
        };
        self.restamp_catalog_or_rebuild(pre_dv);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use phoenix_core::{CropRect, ItemEdit, ItemId};

    use crate::library::LiveLibrary;
    use crate::library::tests::seeded_library;

    fn edit() -> ItemEdit {
        ItemEdit {
            turns: 1,
            flip_h: true,
            crop: Some(CropRect {
                x: 100,
                y: 200,
                w: 30_000,
                h: 20_000,
            }),
        }
    }

    #[test]
    fn edits_persist_across_reopening() {
        let (lib, dir) = seeded_library("item-edits");
        assert!(lib.load_item_edits().expect("read").is_empty());
        lib.set_item_edit(ItemId(3), Some(edit())).expect("set");
        assert_eq!(lib.item_edit(ItemId(3)).expect("read edit"), Some(edit()));
        let reopened = LiveLibrary::open(&lib.db_path).expect("reopen");
        let all = reopened.load_item_edits().expect("read");
        assert_eq!(all.len(), 1);
        assert_eq!(all.get(&ItemId(3)), Some(&edit()));
        // Reset removes the row.
        lib.set_item_edit(ItemId(3), None).expect("clear");
        assert_eq!(lib.item_edit(ItemId(3)).expect("read edit"), None);
        assert!(
            LiveLibrary::open(&lib.db_path)
                .expect("open")
                .load_item_edits()
                .expect("read")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn saving_an_edit_keeps_the_warm_catalog_but_never_hides_a_foreign_write() {
        use crate::library::tests::install_catalog;
        let (lib, dir) = seeded_library("item-edits-catalog");
        install_catalog(&lib);
        // Our own write is bookkeeping the catalog does not index: it stays warm and current.
        lib.set_item_edit(ItemId(3), Some(edit())).expect("set");
        assert!(
            lib.with_fresh_catalog(|_| ()).is_some(),
            "an edit must not force a catalog rebuild"
        );
        // A write from somewhere else (another process, the Eagle sync) is not ours to hide:
        // the next edit must drop the catalog so it is rebuilt, not re-stamp it as current.
        let other = rusqlite::Connection::open(&lib.db_path).expect("second connection");
        other
            .execute("UPDATE items SET rating = 5 WHERE id = 1", [])
            .expect("foreign write");
        lib.set_item_edit(ItemId(3), None).expect("clear");
        assert!(
            lib.with_fresh_catalog(|_| ()).is_none(),
            "a foreign write between catalog build and our edit invalidates the catalog"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_edit_for_an_unknown_item_is_an_error_not_a_dangling_row() {
        let (lib, dir) = seeded_library("item-edits-missing");
        assert!(lib.set_item_edit(ItemId(9_999), Some(edit())).is_err());
        assert!(lib.load_item_edits().expect("read").is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hard_deleting_an_item_drops_its_edit() {
        let (lib, dir) = seeded_library("item-edits-delete");
        lib.set_item_edit(ItemId(2), Some(edit())).expect("set");
        lib.batch_move_to_trash(&[ItemId(2)], 5).expect("trash");
        // Trashed items keep their edit (restoring brings it back).
        assert_eq!(lib.item_edit(ItemId(2)).expect("read edit"), Some(edit()));
        lib.empty_trash().expect("empty trash");
        assert_eq!(lib.item_edit(ItemId(2)).expect("read edit"), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
