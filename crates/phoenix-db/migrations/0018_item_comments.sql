-- Schema v18: item comments, a sparse table of notes pinned to an image region, a media
-- timestamp, or the item as a whole (Eagle's per-item `comments`). Region geometry is in
-- source-image pixels and a timestamp in seconds, exactly as Eagle stores them, so an Eagle
-- round-trip is lossless. `eagle_extra_json` keeps comment keys Suzaku does not model.
-- `suzaku_edit_ms` is set when Suzaku wrote the comment and cleared once Sync to Eagle has written
-- it, so an Eagle import keeps that comment while still taking Eagle's other comments.
CREATE TABLE IF NOT EXISTS item_comments (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    comment_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('item', 'region', 'time')),
    x REAL,
    y REAL,
    width REAL,
    height REAL,
    at_seconds REAL,
    body TEXT NOT NULL DEFAULT '',
    created_at_ms INTEGER NOT NULL,
    modified_at_ms INTEGER NOT NULL,
    eagle_extra_json TEXT,
    suzaku_edit_ms INTEGER,
    UNIQUE (item_id, comment_id)
);

-- Comments Suzaku deleted that Eagle may still have: an Eagle import does not bring them back,
-- and Sync to Eagle removes them from Eagle's array. Cleared once Sync to Eagle ran.
CREATE TABLE IF NOT EXISTS item_comment_tombstones (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    comment_id TEXT NOT NULL,
    deleted_at_ms INTEGER NOT NULL,
    PRIMARY KEY (item_id, comment_id)
) WITHOUT ROWID;

-- Trigram search over comment text (Latin words and CJK substrings), like `items_fts`.
CREATE VIRTUAL TABLE IF NOT EXISTS item_comments_fts USING fts5(
    body,
    content='item_comments',
    content_rowid='id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS item_comments_fts_ai AFTER INSERT ON item_comments BEGIN
    INSERT INTO item_comments_fts(rowid, body) VALUES (new.id, new.body);
END;

CREATE TRIGGER IF NOT EXISTS item_comments_fts_ad AFTER DELETE ON item_comments BEGIN
    INSERT INTO item_comments_fts(item_comments_fts, rowid, body) VALUES ('delete', old.id, old.body);
END;

CREATE TRIGGER IF NOT EXISTS item_comments_fts_au AFTER UPDATE OF body ON item_comments
WHEN old.body IS NOT new.body
BEGIN
    INSERT INTO item_comments_fts(item_comments_fts, rowid, body) VALUES ('delete', old.id, old.body);
    INSERT INTO item_comments_fts(rowid, body) VALUES (new.id, new.body);
END;
