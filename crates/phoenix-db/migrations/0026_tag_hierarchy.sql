-- Hierarchical parent-child tags on `tags` (v26).
--
-- The nullable `parent_id INTEGER REFERENCES tags(id) ON DELETE SET NULL` column is added by
-- `schema::apply_0026_tag_hierarchy`, which checks `PRAGMA table_info(tags)` first so replaying
-- migrations over a newer database is always harmless; this file holds only the idempotent
-- parent-lookup index.
CREATE INDEX IF NOT EXISTS idx_tags_parent ON tags(parent_id);
