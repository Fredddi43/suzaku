-- Tombstones for hard-deleted items (Empty Trash, daemon deletes). A synced client can only
-- learn that an item is gone if the server remembers it: `GET /api/sync/delta` reports these
-- as `deletedIds`. A trigger records every `DELETE FROM items`, whichever process runs it.
CREATE TABLE IF NOT EXISTS deleted_items (
    eagle_id TEXT PRIMARY KEY,
    item_id INTEGER NOT NULL,
    deleted_at_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_deleted_items_at ON deleted_items (deleted_at_ms);

CREATE TRIGGER IF NOT EXISTS items_deleted_tombstone AFTER DELETE ON items BEGIN
    INSERT OR REPLACE INTO deleted_items (eagle_id, item_id, deleted_at_ms)
    VALUES (old.eagle_id, old.id, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER));
END;

-- Records when deletion tracking started; currently stored for future resync support and
-- not yet read by the sync endpoint.
INSERT OR IGNORE INTO schema_meta (key, value)
VALUES ('tombstones_since_ms', CAST(CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) AS TEXT));
