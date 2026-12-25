-- Secondary indexes eliminating full table scans in folder and tag APIs (b7e3f83a).
CREATE INDEX IF NOT EXISTS idx_tags_group_id ON tags(group_id, name);
CREATE INDEX IF NOT EXISTS idx_tag_groups_name_nocase ON tag_groups(name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_folders_modified_at_id ON folders(modified_at_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_folders_name ON folders(name);
CREATE INDEX IF NOT EXISTS idx_folders_name_nocase ON folders(name COLLATE NOCASE);
