-- Schema v7: non-destructive image edits per item (orientation + crop).
--
-- The original file is never modified (an adopted Eagle library may still be in use by another
-- app); the edit lives here and is applied whenever the image is decoded for display or export.
-- Sparse by design: only edited items have a row, so a 1.5M-item library adds no per-item cost.
-- `crop_*` are integer units of 1/65536 of the source width/height (NULL = no crop).
CREATE TABLE IF NOT EXISTS item_edits (
    item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    turns INTEGER NOT NULL DEFAULT 0 CHECK (turns BETWEEN 0 AND 3),
    flip_h INTEGER NOT NULL DEFAULT 0,
    crop_x INTEGER,
    crop_y INTEGER,
    crop_w INTEGER,
    crop_h INTEGER,
    updated_at_ms INTEGER NOT NULL
);
