//! Funscript choices of live-library videos (`funscript_links` table): which script a video plays
//! with when the user picked one, plus the per-video sync offset and invert flag. Reads and
//! writes only Suzaku's own SQLite database; the library's files are never touched.

use phoenix_core::ItemId;
use phoenix_db::funscript::{FunscriptLink, LibraryScript, LinkTarget};

use super::{LiveLibrary, now_ms, storage_err};

impl LiveLibrary {
    pub fn funscript_link(&self, video: ItemId) -> phoenix_core::Result<Option<FunscriptLink>> {
        let db = self.aux();
        phoenix_db::funscript::get_link(db.conn(), video)
    }

    /// Funscript items sharing a folder with `video`.
    pub fn funscripts_in_folders(&self, video: ItemId) -> phoenix_core::Result<Vec<LibraryScript>> {
        let db = self.aux();
        phoenix_db::funscript::funscripts_in_video_folders(db.conn(), video)
    }

    /// Funscript items whose name contains `needle`, for the manual picker.
    pub fn search_funscripts(
        &self,
        needle: &str,
        limit: usize,
    ) -> phoenix_core::Result<Vec<LibraryScript>> {
        let db = self.aux();
        phoenix_db::funscript::search_library_funscripts(db.conn(), needle, limit)
    }

    /// Records the manual script choice of `video`.
    pub fn set_funscript_target(
        &self,
        video: ItemId,
        target: &LinkTarget,
        display_name: &str,
    ) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| {
            phoenix_db::funscript::set_target(conn, video, target, display_name, now_ms())
        })
    }

    /// Forgets the manual choice (automatic matching again), keeping offset and invert.
    pub fn clear_funscript_target(&self, video: ItemId) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| phoenix_db::funscript::clear_target(conn, video))
    }

    /// Saves the per-video offset and invert flag.
    pub fn set_funscript_settings(
        &self,
        video: ItemId,
        offset_ms: i32,
        inverted: bool,
    ) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| {
            phoenix_db::funscript::set_settings(conn, video, offset_ms, inverted, now_ms())
        })
    }

    /// Funscript links never change what the catalog indexes, so the catalog is re-stamped, not
    /// rebuilt, after a write (as for item edits).
    fn funscript_write(
        &self,
        write: impl FnOnce(&phoenix_db::SqlConnection) -> phoenix_core::Result<()>,
    ) -> phoenix_core::Result<()> {
        let pre_dv = {
            let mut db = self.lock_writer_ready()?;
            let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
            write(&tx)?;
            tx.commit().map_err(storage_err)?;
            pre_dv
        };
        self.restamp_catalog_or_rebuild(pre_dv);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use phoenix_core::ItemId;
    use phoenix_db::funscript::LinkTarget;

    use crate::library::tests::seeded_library;

    #[test]
    fn links_persist_across_reopening_and_never_touch_other_tables() {
        let (lib, dir) = seeded_library("funscript-links");
        assert_eq!(lib.funscript_link(ItemId(3)).expect("read"), None);
        lib.set_funscript_target(
            ItemId(3),
            &LinkTarget::File("D:\\x\\a.funscript".into()),
            "a.funscript",
        )
        .expect("set");
        lib.set_funscript_settings(ItemId(3), -120, true)
            .expect("settings");
        let reopened = crate::library::LiveLibrary::open(&lib.db_path).expect("reopen");
        let link = reopened
            .funscript_link(ItemId(3))
            .expect("read")
            .expect("row");
        assert_eq!(
            link.target,
            Some(LinkTarget::File("D:\\x\\a.funscript".into()))
        );
        assert_eq!((link.offset_ms, link.inverted), (-120, true));
        lib.clear_funscript_target(ItemId(3)).expect("clear");
        let link = lib
            .funscript_link(ItemId(3))
            .expect("read")
            .expect("settings stay");
        assert_eq!(link.target, None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
