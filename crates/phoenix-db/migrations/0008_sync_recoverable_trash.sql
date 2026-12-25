-- Schema v8: items the Eagle sync trashed stay recoverable, and id allocation is cheap.
--
-- * `deleted_items.reimportable`: set by the tombstone trigger when the hard-deleted row was
--   in the trash through no edit of the user's (`suzaku_edited` trash bit clear: Eagle's own
--   trash mirrored in, or an item the sync flagged missing). The 30-day purge and Empty Trash
--   already leave such rows alone (`PURGEABLE_TRASH_SQL`); this is the backstop for a row that
--   is removed by other means. The tombstone still tells sync clients the item is gone, but it
--   must not block the Eagle sync from importing the same Eagle id again when it turns up live
--   in the library (a drive hiccup, a library copied back, an Eagle trash restored).
-- * `idx_deleted_items_item_id`: id allocation reads `MAX(item_id)` of the tombstones on every
--   write chunk; without an index that was a scan of the whole table under the write lock.
-- * `idx_items_sync_missing`: the sync re-checks the items it flagged missing (mask bit 32)
--   on every forced pass; a partial index keeps that from scanning 1.5M rows.
--   (The `reimportable` column itself is added by `schema::apply_0008_sync_recoverable_trash`
--   only when it is missing, so a replayed migration does not fail.)

CREATE INDEX IF NOT EXISTS idx_deleted_items_item_id ON deleted_items (item_id);

CREATE INDEX IF NOT EXISTS idx_items_sync_missing ON items (id) WHERE (suzaku_edited & 32) != 0;

DROP TRIGGER IF EXISTS items_deleted_tombstone;
CREATE TRIGGER items_deleted_tombstone AFTER DELETE ON items BEGIN
    INSERT OR REPLACE INTO deleted_items (eagle_id, item_id, deleted_at_ms, reimportable)
    VALUES (
        old.eagle_id,
        old.id,
        CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER),
        CASE WHEN old.trashed_at_ms IS NOT NULL AND (old.suzaku_edited & 16) = 0 THEN 1 ELSE 0 END
    );
END;
