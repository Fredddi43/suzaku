-- Phoenix canonical SQLite schema v1 (D3, D16, D17, D23)
-- Single-writer SQLite schema with normalized relations, tag provenance, palettes,
-- FTS5 trigram search (Latin + CJK), 90-day op_log, 30-day trash, devices, and AI jobs.

CREATE TABLE IF NOT EXISTS schema_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS items (
    id INTEGER PRIMARY KEY,
    eagle_id TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    ext TEXT NOT NULL,
    kind TEXT NOT NULL,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    width INTEGER NOT NULL DEFAULT 0,
    height INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    modified_at_ms INTEGER NOT NULL,
    rating INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5),
    content_rating TEXT NOT NULL DEFAULT 'unrated',
    favourite INTEGER NOT NULL DEFAULT 0,
    seen INTEGER NOT NULL DEFAULT 0,
    trashed_at_ms INTEGER,
    url TEXT,
    annotation TEXT,
    tags_text TEXT NOT NULL DEFAULT '',
    blake3_hash BLOB,
    phash INTEGER,
    thumbhash BLOB,
    eagle_extra_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_items_created_at ON items (created_at_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_items_modified_at ON items (modified_at_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_items_blake3 ON items (blake3_hash) WHERE blake3_hash IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_items_phash ON items (phash) WHERE phash IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_items_trashed ON items (trashed_at_ms) WHERE trashed_at_ms IS NOT NULL;

CREATE TABLE IF NOT EXISTS folders (
    id INTEGER PRIMARY KEY,
    eagle_id TEXT UNIQUE,
    parent_id INTEGER REFERENCES folders(id) ON DELETE SET NULL,
    name TEXT NOT NULL,
    description TEXT,
    tags_json TEXT NOT NULL DEFAULT '[]',
    modified_at_ms INTEGER NOT NULL DEFAULT 0,
    sort_order INTEGER NOT NULL DEFAULT 0,
    cover_item_id INTEGER REFERENCES items(id) ON DELETE SET NULL,
    pinned INTEGER NOT NULL DEFAULT 0,
    eagle_extra_json TEXT
);

CREATE INDEX IF NOT EXISTS idx_folders_parent ON folders (parent_id, sort_order);

CREATE TABLE IF NOT EXISTS item_folders (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    position INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (item_id, folder_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_item_folders_folder ON item_folders (folder_id, position, item_id);

CREATE TABLE IF NOT EXISTS tag_groups (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    color_hex TEXT NOT NULL,
    collapsed_by_default INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS tags (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    group_id INTEGER REFERENCES tag_groups(id) ON DELETE SET NULL
);

CREATE TABLE IF NOT EXISTS item_tags (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    suggested INTEGER NOT NULL DEFAULT 0,
    source TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    confidence_bps INTEGER,
    PRIMARY KEY (item_id, tag_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_item_tags_tag ON item_tags (tag_id, suggested, item_id);

CREATE TABLE IF NOT EXISTS item_palettes (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    rank INTEGER NOT NULL,
    r INTEGER NOT NULL,
    g INTEGER NOT NULL,
    b INTEGER NOT NULL,
    ratio REAL NOT NULL,
    oklab_bin INTEGER NOT NULL,
    PRIMARY KEY (item_id, rank)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_item_palettes_bin ON item_palettes (oklab_bin, item_id);

-- Trigram tokenizer supports both Latin words and CJK/Japanese substrings (e.g. 白猫, メイド).
CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(
    name,
    annotation,
    url,
    tags_text,
    content='items',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS items_fts_ai AFTER INSERT ON items BEGIN
    INSERT INTO items_fts(rowid, name, annotation, url, tags_text)
    VALUES (new.id, new.name, COALESCE(new.annotation, ''), COALESCE(new.url, ''), new.tags_text);
END;

CREATE TRIGGER IF NOT EXISTS items_fts_ad AFTER DELETE ON items BEGIN
    INSERT INTO items_fts(items_fts, rowid, name, annotation, url, tags_text)
    VALUES ('delete', old.id, old.name, COALESCE(old.annotation, ''), COALESCE(old.url, ''), old.tags_text);
END;

CREATE TRIGGER IF NOT EXISTS items_fts_au AFTER UPDATE OF name, annotation, url, tags_text ON items BEGIN
    INSERT INTO items_fts(items_fts, rowid, name, annotation, url, tags_text)
    VALUES ('delete', old.id, old.name, COALESCE(old.annotation, ''), COALESCE(old.url, ''), old.tags_text);
    INSERT INTO items_fts(rowid, name, annotation, url, tags_text)
    VALUES (new.id, new.name, COALESCE(new.annotation, ''), COALESCE(new.url, ''), new.tags_text);
END;

CREATE TABLE IF NOT EXISTS change_sets (
    id INTEGER PRIMARY KEY,
    summary TEXT NOT NULL,
    actor TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    state TEXT NOT NULL,
    ops_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS op_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    change_set_id INTEGER NOT NULL REFERENCES change_sets(id) ON DELETE CASCADE,
    timestamp_ms INTEGER NOT NULL,
    device_id TEXT NOT NULL,
    forward_json TEXT NOT NULL,
    inverse_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_op_log_change_set ON op_log (change_set_id, seq);
CREATE INDEX IF NOT EXISTS idx_op_log_timestamp ON op_log (timestamp_ms);

CREATE TABLE IF NOT EXISTS devices (
    device_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    platform TEXT NOT NULL,
    public_key_hex TEXT NOT NULL UNIQUE,
    paired_at_ms INTEGER NOT NULL,
    last_seen_ms INTEGER,
    revoked INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS ai_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    job_kind TEXT NOT NULL,
    model_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    UNIQUE (item_id, job_kind, model_id)
);

CREATE INDEX IF NOT EXISTS idx_ai_jobs_status ON ai_jobs (status, created_at_ms);
