-- Migration 0005 ran ANALYZE before the first import. The two initial
-- FTS5 bookkeeping rows made each range deletion during a segment merge
-- scan the entire shadow table. Restore SQLite's default row estimate for
-- tiny initial samples only. Preserve real statistics from populated stores.
-- ANALYZE sqlite_schema reloads planner state without scanning the library.
ANALYZE sqlite_schema;
UPDATE sqlite_stat1 SET stat = '1048576'
    WHERE tbl = 'items_fts_data' AND idx IS NULL AND CAST(stat AS INTEGER) < 32;
ANALYZE sqlite_schema;

-- Only changes to indexed text should emit FTS5 records. The migration
-- reinstalls the same trigger definitions used at the end of a bulk import.
DROP TRIGGER IF EXISTS items_fts_au;

-- A dropped tree may contain thousands of siblings. Resolve a repeated
-- folder by parent and name in display order without scanning all siblings.
CREATE INDEX IF NOT EXISTS idx_folders_parent_name
    ON folders(parent_id, name COLLATE NOCASE, sort_order);
