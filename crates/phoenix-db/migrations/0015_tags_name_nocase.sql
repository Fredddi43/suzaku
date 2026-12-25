-- Schema v15: case-insensitive index on `tags(name COLLATE NOCASE)` so
-- `WHERE name = ? COLLATE NOCASE` lookups (`phoenixd` `ids_named`, `tag_api.rs`,
-- `reviewed_tags.rs`, and desktop `push_dsl_sql`) seek via covering index instead of scanning `tags`.
CREATE INDEX IF NOT EXISTS idx_tags_name_nocase ON tags (name COLLATE NOCASE);
