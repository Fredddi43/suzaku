-- Schema v6: which fields Suzaku (not Eagle) last edited on an item, so the Eagle sync never
-- reverts them. `suzaku_edited` is a bitmask:
--   1 name · 2 rating · 4 annotation · 8 url · 16 trash state (trashed_at_ms NULL-ness)
--   32 "missing": set by the Eagle sync (never by this trigger) on an item it moved to the
--      trash because the item's folder vanished from the Eagle library.
-- The trigger marks every writer's edit (desktop, daemon, CLI, undo); the Eagle sync rewrites
-- the mask itself, in the same transaction as its own update, so it never marks a field.
-- Edits made before this migration are not tracked.
--
-- This file holds only the idempotent part (the trigger). The column itself and the one-off
-- trash backfill are applied by `schema::apply_0006_suzaku_edited`, which checks what is
-- actually in the database instead of trusting `user_version`: a database from the image-edits
-- dev branch is at v6 without the column, and one from an early dev build lacks the backfill.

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
