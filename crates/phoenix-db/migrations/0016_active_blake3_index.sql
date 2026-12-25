-- Schema v16: replace `idx_items_blake3 (blake3_hash) WHERE blake3_hash IS NOT NULL` with a
-- partial index over active items only. Every content-hash query (assistant and desktop
-- duplicate groups, import dedupe by hash) also filters `trashed_at_ms IS NULL`; the old index
-- had to read each row from `items` to check that. Leading with `trashed_at_ms` (always NULL
-- here), like the other `idx_items_active_*` indexes, makes it covering and gives it the
-- longer equality prefix, so the planner prefers it over those even without `sqlite_stat1`.
DROP INDEX IF EXISTS idx_items_blake3;
CREATE INDEX IF NOT EXISTS idx_items_active_blake3
    ON items (trashed_at_ms, blake3_hash)
    WHERE blake3_hash IS NOT NULL AND trashed_at_ms IS NULL;

-- Refresh SQLite's in-memory planner state without scanning tables.
ANALYZE sqlite_schema;
