-- Schema v6: which fields Suzaku (not Eagle) last edited on an item, so the Eagle sync never
-- reverts them. `suzaku_edited` is a bitmask:
--   1 name · 2 rating · 4 annotation · 8 url · 16 trash state (trashed_at_ms NULL-ness)
--   32 "missing": set by the Eagle sync (never by this trigger) on an item it moved to the
--      trash because the item's folder vanished from the Eagle library.
-- The trigger marks every writer's edit (desktop, daemon, CLI, undo); the Eagle sync rewrites
-- the mask itself, in the same transaction as its own update, so it never marks a field.
-- Edits made before this migration are not tracked.

ALTER TABLE items ADD COLUMN suzaku_edited INTEGER NOT NULL DEFAULT 0;

-- Items already in the trash keep their trash state: before this migration nothing could tell
-- an Eagle trash from a Suzaku one, and the Eagle sync used to leave trash alone.
UPDATE items SET suzaku_edited = 16 WHERE trashed_at_ms IS NOT NULL;

CREATE TRIGGER IF NOT EXISTS items_suzaku_edit_track
AFTER UPDATE OF name, rating, annotation, url, trashed_at_ms ON items
WHEN old.name IS NOT new.name
  OR old.rating IS NOT new.rating
  OR old.annotation IS NOT new.annotation
  OR old.url IS NOT new.url
  OR (old.trashed_at_ms IS NULL) IS NOT (new.trashed_at_ms IS NULL)
BEGIN
    UPDATE items SET suzaku_edited = suzaku_edited
        | (CASE WHEN old.name IS NOT new.name THEN 1 ELSE 0 END)
        | (CASE WHEN old.rating IS NOT new.rating THEN 2 ELSE 0 END)
        | (CASE WHEN old.annotation IS NOT new.annotation THEN 4 ELSE 0 END)
        | (CASE WHEN old.url IS NOT new.url THEN 8 ELSE 0 END)
        | (CASE WHEN (old.trashed_at_ms IS NULL) IS NOT (new.trashed_at_ms IS NULL) THEN 16 ELSE 0 END)
    WHERE id = new.id;
END;
