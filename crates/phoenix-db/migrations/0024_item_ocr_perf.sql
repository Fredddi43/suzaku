-- Schema v24: partial covering index for short OCR LIKE searches, guarded FTS5 triggers
-- that skip textless negative markers (has_text = 0), and compaction of any pre-existing
-- empty item_ocr_fts entries created under schema v23.

-- Covering partial index over text-bearing OCR rows so 1-2 character LIKE queries scan only
-- positive extractions instead of the full item_ocr table.
CREATE INDEX IF NOT EXISTS idx_item_ocr_has_text_cover
    ON item_ocr(item_id, ocr_text)
    WHERE has_text = 1;

-- Replace unconditional v23 triggers with guarded triggers that only write to item_ocr_fts
-- when has_text = 1 AND ocr_text <> '', handling 0->1, 1->0, 1->1, and DELETE cleanly.
DROP TRIGGER IF EXISTS item_ocr_fts_ai;
DROP TRIGGER IF EXISTS item_ocr_fts_ad;
DROP TRIGGER IF EXISTS item_ocr_fts_au;

CREATE TRIGGER item_ocr_fts_ai AFTER INSERT ON item_ocr
WHEN new.has_text = 1 AND new.ocr_text <> ''
BEGIN
    INSERT INTO item_ocr_fts(rowid, ocr_text) VALUES (new.item_id, new.ocr_text);
END;

CREATE TRIGGER item_ocr_fts_ad AFTER DELETE ON item_ocr
WHEN old.has_text = 1 AND old.ocr_text <> ''
BEGIN
    INSERT INTO item_ocr_fts(item_ocr_fts, rowid, ocr_text)
    VALUES ('delete', old.item_id, old.ocr_text);
END;

CREATE TRIGGER item_ocr_fts_au AFTER UPDATE OF has_text, ocr_text ON item_ocr
WHEN ((old.has_text = 1 AND old.ocr_text <> '')
      OR (new.has_text = 1 AND new.ocr_text <> ''))
 AND (old.has_text IS NOT new.has_text OR old.ocr_text IS NOT new.ocr_text)
BEGIN
    INSERT INTO item_ocr_fts(item_ocr_fts, rowid, ocr_text)
    SELECT 'delete', old.item_id, old.ocr_text
    WHERE old.has_text = 1 AND old.ocr_text <> '';

    INSERT INTO item_ocr_fts(rowid, ocr_text)
    SELECT new.item_id, new.ocr_text
    WHERE new.has_text = 1 AND new.ocr_text <> '';
END;

-- Compact any pre-existing empty FTS5 entries from schema v23 without running FTS5 'rebuild'
-- (an external-content rebuild against item_ocr would re-index has_text = 0 rows).
INSERT INTO item_ocr_fts(item_ocr_fts) VALUES ('delete-all');
INSERT INTO item_ocr_fts(rowid, ocr_text)
SELECT item_id, ocr_text
FROM item_ocr
WHERE has_text = 1 AND ocr_text <> '';
