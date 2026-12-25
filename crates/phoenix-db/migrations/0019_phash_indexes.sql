-- Covering partial indexes for active image pHash lookups and unhashed-image backfill scans.
CREATE INDEX IF NOT EXISTS idx_items_active_phash
    ON items (id, phash)
    WHERE trashed_at_ms IS NULL
      AND phash IS NOT NULL
      AND kind IN ('image', 'animated_image');

CREATE INDEX IF NOT EXISTS idx_items_unhashed_images
    ON items (id)
    WHERE trashed_at_ms IS NULL
      AND phash IS NULL
      AND kind IN ('image', 'animated_image');
