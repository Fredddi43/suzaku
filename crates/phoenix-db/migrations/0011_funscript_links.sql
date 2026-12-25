-- Schema v11: funscript associations and per-video script settings.
--
-- Sparse, like `item_edits`: a row exists only for a video the user chose a script for, or tuned
-- (sync offset, invert). Scripts found by name (next to the video, or a funscript item in the same
-- library folder) are resolved on demand and need no row. Nothing here is written into the
-- library's own files.
--
-- `kind` says what the manual choice points at:
--   * `file`    an absolute path on disk, outside or inside the library (never copied);
--   * `library` another library item (`library_item_id`), a funscript the library holds;
--   * `upload`  a script a phone sent: kept as `stored_name` in Suzaku's own data folder;
--   * NULL      settings only (offset / invert), the script is found automatically.
CREATE TABLE IF NOT EXISTS funscript_links (
    item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    kind TEXT CHECK (kind IS NULL OR kind IN ('file', 'library', 'upload')),
    library_item_id INTEGER REFERENCES items(id) ON DELETE SET NULL,
    file_path TEXT,
    stored_name TEXT,
    display_name TEXT,
    offset_ms INTEGER NOT NULL DEFAULT 0,
    inverted INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_funscript_links_library
    ON funscript_links (library_item_id) WHERE library_item_id IS NOT NULL;
