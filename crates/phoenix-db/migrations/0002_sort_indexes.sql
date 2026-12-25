-- Sort-key indexes for the desktop grid (`ORDER BY name COLLATE NOCASE / size_bytes / rating`).
-- Without them, sorting a 1.5M-item library by these keys scans and sorts the whole table.
-- `IF NOT EXISTS` keeps the migration idempotent for databases that already carry them.
CREATE INDEX IF NOT EXISTS idx_items_name_nocase ON items (name COLLATE NOCASE, id);
CREATE INDEX IF NOT EXISTS idx_items_size_bytes ON items (size_bytes, id);
CREATE INDEX IF NOT EXISTS idx_items_rating ON items (rating, created_at_ms DESC, id);
