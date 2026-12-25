-- Partial covering sort and filter indexes for large libraries (100k-1.5M+ items).
-- Including `trashed_at_ms` alongside `(width, height)` in the partial index lets SQLite's
-- planner satisfy `SELECT id, width, height FROM items WHERE trashed_at_ms IS NULL ORDER BY ...`
-- as a true COVERING INDEX scan (zero random table B-tree lookups across 1.5M rows).
CREATE INDEX IF NOT EXISTS idx_items_active_created_cov
    ON items (trashed_at_ms, created_at_ms DESC, id DESC, width, height)
    WHERE trashed_at_ms IS NULL;

CREATE INDEX IF NOT EXISTS idx_items_active_name_cov
    ON items (trashed_at_ms, name COLLATE NOCASE, id, width, height)
    WHERE trashed_at_ms IS NULL;

CREATE INDEX IF NOT EXISTS idx_items_active_size_cov
    ON items (trashed_at_ms, size_bytes DESC, id DESC, width, height)
    WHERE trashed_at_ms IS NULL;

CREATE INDEX IF NOT EXISTS idx_items_active_rating_cov
    ON items (trashed_at_ms, rating DESC, created_at_ms DESC, id DESC, width, height)
    WHERE trashed_at_ms IS NULL;

CREATE INDEX IF NOT EXISTS idx_items_active_fav
    ON items (trashed_at_ms, created_at_ms DESC, id DESC, width, height, favourite)
    WHERE trashed_at_ms IS NULL AND favourite != 0;

CREATE INDEX IF NOT EXISTS idx_items_active_dup
    ON items (trashed_at_ms, size_bytes, width, height, ext)
    WHERE trashed_at_ms IS NULL AND size_bytes > 0;
