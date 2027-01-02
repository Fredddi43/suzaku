//! Funscript choices of live-library videos (`funscript_links` table): which script a video plays
//! with when the user picked one, plus the per-video sync offset and invert flag. Reads and
//! writes only Suzaku's own SQLite database; the library's files are never touched.

use phoenix_core::{FolderId, ItemId};
use phoenix_db::funscript::{
    FunscriptLink, LibraryScript, LinkTarget, PoolScriptRow, PoolStats, PoolSummary,
    ReviewProposal, VideoSigRow,
};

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

    pub fn upsert_funscript_pool_row(&self, row: &PoolScriptRow) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| phoenix_db::funscript::upsert_pool_script(conn, row))
    }

    pub fn set_funscript_pool_match(
        &self,
        hash: &str,
        matched_item_id: Option<ItemId>,
        match_kind: Option<&str>,
    ) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| {
            phoenix_db::funscript::set_pool_match(conn, hash, matched_item_id, match_kind, now_ms())
        })
    }

    pub fn upsert_funscript_video_sig(&self, sig: &VideoSigRow) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| phoenix_db::funscript::upsert_video_sig(conn, sig))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_funscript_review_proposal(
        &self,
        pool_hash: &str,
        video_item_id: ItemId,
        proposal_kind: &str,
        video_start_ms: u64,
        video_end_ms: u64,
        script_in_ms: u64,
        script_out_ms: u64,
        rate_ppm: i64,
        score_bps: i64,
        margin_bps: i64,
    ) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| {
            phoenix_db::funscript::upsert_review_proposal(
                conn,
                pool_hash,
                video_item_id,
                proposal_kind,
                video_start_ms,
                video_end_ms,
                script_in_ms,
                script_out_ms,
                rate_ppm,
                score_bps,
                margin_bps,
                now_ms(),
            )
        })
    }

    pub fn delete_funscript_review_proposal(&self, id: i64) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| phoenix_db::funscript::delete_review_proposal(conn, id))
    }

    pub fn delete_funscript_review_proposals_for_pool(
        &self,
        pool_hash: &str,
    ) -> phoenix_core::Result<()> {
        self.funscript_write(|conn| {
            phoenix_db::funscript::delete_review_proposals_for_pool(conn, pool_hash)
        })
    }

    pub fn search_funscript_pool_excluding_locked(
        &self,
        needle: &str,
        limit: usize,
        excluded_folders: &[FolderId],
    ) -> phoenix_core::Result<Vec<PoolSummary>> {
        let db = self.aux();
        phoenix_db::funscript::search_pool_funscripts_excluding_folders(
            db.conn(),
            needle,
            limit,
            excluded_folders,
        )
    }

    pub fn funscript_pool_stats_excluding_locked(
        &self,
        excluded_folders: &[FolderId],
    ) -> phoenix_core::Result<PoolStats> {
        let db = self.aux();
        phoenix_db::funscript::pool_stats_excluding_folders(db.conn(), excluded_folders)
    }

    pub fn list_funscript_review_proposals_excluding_locked(
        &self,
        limit: usize,
        excluded_folders: &[FolderId],
    ) -> phoenix_core::Result<Vec<ReviewProposal>> {
        let db = self.aux();
        phoenix_db::funscript::list_review_proposals_excluding_folders(
            db.conn(),
            limit,
            excluded_folders,
        )
    }

    pub fn get_funscript_review_proposal(
        &self,
        id: i64,
    ) -> phoenix_core::Result<Option<ReviewProposal>> {
        let db = self.aux();
        phoenix_db::funscript::get_review_proposal(db.conn(), id)
    }

    /// Migrates a legacy visible `ext = 'funscript'` item row into `funscript_pool`:
    /// rewires `funscript_links` pointing at `old_id` to `LinkTarget::Pool(pool_hash)`,
    /// deletes the clutter row from `items`, and refreshes the in-memory index.
    pub fn retire_legacy_funscript_item(
        &self,
        old_id: ItemId,
        pool_hash: &str,
        display_name: &str,
    ) -> phoenix_core::Result<()> {
        let _pre_dv = {
            let mut db = self.lock_writer_ready()?;
            let (tx, pre_dv) = self.begin_write(db.conn_mut())?;
            phoenix_db::funscript::migrate_library_links_to_pool(
                &tx,
                old_id,
                pool_hash,
                display_name,
                now_ms(),
            )?;
            tx.execute(
                "DELETE FROM items WHERE id = ?1 AND ext = 'funscript'",
                [old_id.0],
            )
            .map_err(storage_err)?;
            tx.commit().map_err(storage_err)?;
            pre_dv
        };
        if let Ok(mut guard) = self.catalog.write() {
            *guard = None;
        }
        self.invalidate_folder_covers_for_items(&[old_id]);
        Ok(())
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
