-- Schema v5: covering partial indexes for fast SQLite filter/sort fallbacks
-- (modified_at, kind, ext, unseen, untagged, palette ratio) and query-planner stats.

CREATE INDEX IF NOT EXISTS idx_items_active_modified_cov
    ON items (trashed_at_ms, modified_at_ms DESC, id DESC, width, height)
    WHERE trashed_at_ms IS NULL;

CREATE INDEX IF NOT EXISTS idx_items_active_kind_created
    ON items (trashed_at_ms, kind, created_at_ms DESC, id DESC, width, height)
    WHERE trashed_at_ms IS NULL;

CREATE INDEX IF NOT EXISTS idx_items_active_ext_created
    ON items (trashed_at_ms, ext, created_at_ms DESC, id DESC, width, height)
    WHERE trashed_at_ms IS NULL;

CREATE INDEX IF NOT EXISTS idx_items_active_unseen
    ON items (trashed_at_ms, created_at_ms DESC, id DESC, width, height, seen)
    WHERE trashed_at_ms IS NULL AND seen = 0;

CREATE INDEX IF NOT EXISTS idx_items_active_untagged
    ON items (trashed_at_ms, created_at_ms DESC, id DESC, width, height, tags_text)
    WHERE trashed_at_ms IS NULL AND tags_text = '';

CREATE INDEX IF NOT EXISTS idx_item_palettes_bin_ratio
    ON item_palettes (oklab_bin, ratio, item_id);

ANALYZE;
