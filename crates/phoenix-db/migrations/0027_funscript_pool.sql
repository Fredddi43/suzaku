-- Schema v27: invisible funscript pool, cached audiovisual signatures for matching/recutting,
-- ambiguous-match review queue, and `kind = 'pool'` support in `funscript_links`.

CREATE TABLE IF NOT EXISTS funscript_links_v27 (
    item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    kind TEXT CHECK (kind IS NULL OR kind IN ('file', 'library', 'upload', 'pool')),
    library_item_id INTEGER REFERENCES items(id) ON DELETE SET NULL,
    file_path TEXT,
    stored_name TEXT,
    display_name TEXT,
    offset_ms INTEGER NOT NULL DEFAULT 0,
    inverted INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);

INSERT OR IGNORE INTO funscript_links_v27
    (item_id, kind, library_item_id, file_path, stored_name, display_name, offset_ms, inverted, updated_at_ms)
SELECT
    item_id, kind, library_item_id, file_path, stored_name, display_name, offset_ms, inverted, updated_at_ms
FROM funscript_links;

DROP TABLE funscript_links;
ALTER TABLE funscript_links_v27 RENAME TO funscript_links;

CREATE INDEX IF NOT EXISTS idx_funscript_links_library
    ON funscript_links (library_item_id) WHERE library_item_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS funscript_pool (
    hash TEXT PRIMARY KEY,
    original_name TEXT NOT NULL,
    axis TEXT NOT NULL DEFAULT 'main',
    group_key TEXT NOT NULL DEFAULT '',
    creator_norm TEXT NOT NULL DEFAULT '',
    series_norm TEXT NOT NULL DEFAULT '',
    title_norm TEXT NOT NULL DEFAULT '',
    date_ymd TEXT,
    variant_flags TEXT NOT NULL DEFAULT '',
    duration_ms INTEGER NOT NULL,
    metadata_duration_ms INTEGER,
    action_count INTEGER NOT NULL,
    chapters_json TEXT NOT NULL DEFAULT '[]',
    pauses_json TEXT NOT NULL DEFAULT '[]',
    speed_env BLOB NOT NULL,
    matched_item_id INTEGER REFERENCES items(id) ON DELETE SET NULL,
    match_kind TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_funscript_pool_axis_matched
    ON funscript_pool (axis, matched_item_id);
CREATE INDEX IF NOT EXISTS idx_funscript_pool_creator
    ON funscript_pool (creator_norm);
CREATE INDEX IF NOT EXISTS idx_funscript_pool_duration
    ON funscript_pool (duration_ms);
CREATE INDEX IF NOT EXISTS idx_funscript_pool_group_key
    ON funscript_pool (group_key);

CREATE TABLE IF NOT EXISTS funscript_video_sigs (
    item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    file_size INTEGER NOT NULL,
    file_mtime_ns INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    dhash_2fps BLOB NOT NULL,
    cuts_10fps BLOB NOT NULL,
    motion_10fps BLOB NOT NULL,
    audio_20hz BLOB NOT NULL DEFAULT X'',
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS funscript_review_queue (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    pool_hash TEXT NOT NULL REFERENCES funscript_pool(hash) ON DELETE CASCADE,
    video_item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    proposal_kind TEXT NOT NULL,
    video_start_ms INTEGER NOT NULL,
    video_end_ms INTEGER NOT NULL,
    script_in_ms INTEGER NOT NULL,
    script_out_ms INTEGER NOT NULL,
    rate_ppm INTEGER NOT NULL DEFAULT 1000000,
    score_bps INTEGER NOT NULL,
    margin_bps INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    UNIQUE(pool_hash, video_item_id, video_start_ms)
);

CREATE INDEX IF NOT EXISTS idx_funscript_review_video
    ON funscript_review_queue (video_item_id);
