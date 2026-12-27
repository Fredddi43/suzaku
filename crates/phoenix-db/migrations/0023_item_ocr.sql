-- Schema v23: persistent on-device OCR text store and trigram FTS5 index per item.
-- Stores both positive extractions (has_text = 1) and negative markers (has_text = 0)
-- keyed by file mtime, file size, and catalog size so restarts never re-scan unchanged
-- or textless images, and upgrading avoids rebuilding items_fts on 1.5M+ row libraries.
CREATE TABLE IF NOT EXISTS item_ocr (
    item_id       INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    file_mtime_ns INTEGER NOT NULL DEFAULT 0,
    file_size     INTEGER NOT NULL DEFAULT 0,
    -- items.size_bytes when the file was scanned; a row is stale once the catalog size changes.
    catalog_size  INTEGER,
    has_text      INTEGER NOT NULL DEFAULT 0,
    ocr_text      TEXT NOT NULL DEFAULT '',
    engine        TEXT NOT NULL DEFAULT '',
    indexed_at_ms INTEGER NOT NULL DEFAULT 0
);

-- Trigram search over extracted image text (Latin words and CJK substrings), like items_fts
-- and item_comments_fts.
CREATE VIRTUAL TABLE IF NOT EXISTS item_ocr_fts USING fts5(
    ocr_text,
    content='item_ocr',
    content_rowid='item_id',
    tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS item_ocr_fts_ai AFTER INSERT ON item_ocr BEGIN
    INSERT INTO item_ocr_fts(rowid, ocr_text) VALUES (new.item_id, new.ocr_text);
END;

CREATE TRIGGER IF NOT EXISTS item_ocr_fts_ad AFTER DELETE ON item_ocr BEGIN
    INSERT INTO item_ocr_fts(item_ocr_fts, rowid, ocr_text) VALUES ('delete', old.item_id, old.ocr_text);
END;

CREATE TRIGGER IF NOT EXISTS item_ocr_fts_au AFTER UPDATE OF ocr_text ON item_ocr
WHEN old.ocr_text IS NOT new.ocr_text
BEGIN
    INSERT INTO item_ocr_fts(item_ocr_fts, rowid, ocr_text) VALUES ('delete', old.item_id, old.ocr_text);
    INSERT INTO item_ocr_fts(rowid, ocr_text) VALUES (new.item_id, new.ocr_text);
END;
