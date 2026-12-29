-- Persistent GPS EXIF coordinates on `item_exif` (v25).
--
-- The four `ADD COLUMN`s (`gps_lat`, `gps_lon`, `gps_alt_m`, `gps_probed`) are applied by
-- `schema::apply_0025_item_gps_exif`, which checks the table first so replaying migrations over a
-- newer database is always harmless; this file holds only the idempotent partial spatial index.
CREATE INDEX IF NOT EXISTS idx_item_exif_gps
    ON item_exif(gps_lat, gps_lon, item_id)
    WHERE gps_lat IS NOT NULL AND gps_lon IS NOT NULL;
