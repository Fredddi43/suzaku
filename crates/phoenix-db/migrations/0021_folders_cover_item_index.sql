-- Partial index on folders.cover_item_id so permanent item deletes and bulk trash
-- purges enforcing `ON DELETE SET NULL` seek directly instead of scanning `folders`.
CREATE INDEX IF NOT EXISTS idx_folders_cover_item_id
    ON folders(cover_item_id)
    WHERE cover_item_id IS NOT NULL;
