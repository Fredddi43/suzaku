-- Schema v14: prune five redundant indexes superseded by covering partial indexes
-- from 0004_perf_indexes.sql and the ratio-covering palette index from 0005_filter_indexes.sql.
--
-- Kept intentionally:
-- * `idx_items_modified_at`: used by `GET /api/sync/delta`, which pages across both active
--   and trashed items ordered by `(modified_at_ms, id)`.
-- * `idx_item_palettes_bin_ratio`: covers `(oklab_bin, ratio, item_id)` (plus PK `rank`),
--   strictly superseding `idx_item_palettes_bin (oklab_bin, item_id)`.
DROP INDEX IF EXISTS idx_items_created_at;
DROP INDEX IF EXISTS idx_items_name_nocase;
DROP INDEX IF EXISTS idx_items_size_bytes;
DROP INDEX IF EXISTS idx_items_rating;
DROP INDEX IF EXISTS idx_item_palettes_bin;

-- Refresh SQLite's in-memory planner state without scanning tables.
ANALYZE sqlite_schema;
