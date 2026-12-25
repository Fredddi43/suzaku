-- Schema v9: indexed colour-filter keys on `item_palettes`.
--
-- The SQL colour filter used to compare `srgb_bin(r, g, b)` / `rgb_bucket(r, g, b)` with the
-- wanted bins, which no index can serve: it scanned the whole palette table (millions of rows
-- on a 1.5M-item library). These two columns hold the same values precomputed:
--
-- * `exact_bin`   the swatch's exact OKLab bin (a placeholder swatch, black RGB with a real
--                 stored bin, keeps its stored bin)
-- * `hue_bucket`  the swatch's colour bucket index (`-1` when it belongs to none)
--
-- They start NULL. The desktop app fills them in the background (it owns the colour maths) and
-- the SQL filter reads a still-NULL row the old, slower way, so a row written by another
-- writer (the daemon, the CLI) is always correct and only fast once it is filled.
--
-- The two `ADD COLUMN`s are applied by `schema::apply_0009_palette_keys`, which checks the table
-- first (replaying migrations over a newer database must be harmless); this file holds only the
-- idempotent indexes.

CREATE INDEX IF NOT EXISTS idx_item_palettes_exact_bin ON item_palettes (exact_bin, item_id);
CREATE INDEX IF NOT EXISTS idx_item_palettes_hue_bucket ON item_palettes (hue_bucket, item_id);
