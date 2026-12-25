-- Persistent extracted camera EXIF metadata per item (v22).
-- Stores both positive camera metadata (has_exif = 1) and negative probe markers (has_exif = 0)
-- keyed by file mtime and size so restarts never re-scan disk headers and single-image edits
-- never invalidate the library's EXIF index.
CREATE TABLE IF NOT EXISTS item_exif (
    item_id           INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    file_mtime_ns     INTEGER NOT NULL DEFAULT 0,
    file_size         INTEGER NOT NULL DEFAULT 0,
    -- items.size_bytes when the file was probed. A row is stale once the catalog size moves on;
    -- comparing file_size instead would never settle where the catalog and the disk disagree.
    catalog_size      INTEGER,
    has_exif          INTEGER NOT NULL DEFAULT 0,
    camera_make       TEXT,
    camera_model      TEXT,
    camera_label      TEXT,
    lens_model        TEXT,
    iso               INTEGER,
    aperture          REAL,
    focal_length_mm   REAL,
    focal_length_35mm INTEGER,
    exposure_secs     REAL,
    exposure_label    TEXT,
    taken_at          TEXT,
    indexed_at_ms     INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_item_exif_camera
    ON item_exif(camera_label COLLATE NOCASE, item_id)
    WHERE camera_label IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_item_exif_lens
    ON item_exif(lens_model COLLATE NOCASE, item_id)
    WHERE lens_model IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_item_exif_iso
    ON item_exif(iso, item_id)
    WHERE iso IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_item_exif_aperture
    ON item_exif(aperture, item_id)
    WHERE aperture IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_item_exif_focal
    ON item_exif(focal_length_mm, item_id)
    WHERE focal_length_mm IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_item_exif_exposure
    ON item_exif(exposure_secs, item_id)
    WHERE exposure_secs IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_item_exif_taken
    ON item_exif(taken_at, item_id)
    WHERE taken_at IS NOT NULL;
