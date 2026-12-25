-- Used after both a schema upgrade and a bulk adoption.
CREATE TRIGGER IF NOT EXISTS items_fts_ai AFTER INSERT ON items BEGIN
    INSERT INTO items_fts(rowid, name, annotation, url, tags_text)
    VALUES (new.id, new.name, COALESCE(new.annotation, ''), COALESCE(new.url, ''), new.tags_text);
END;

CREATE TRIGGER IF NOT EXISTS items_fts_ad AFTER DELETE ON items BEGIN
    INSERT INTO items_fts(items_fts, rowid, name, annotation, url, tags_text)
    VALUES ('delete', old.id, old.name, COALESCE(old.annotation, ''), COALESCE(old.url, ''), old.tags_text);
END;

CREATE TRIGGER IF NOT EXISTS items_fts_au AFTER UPDATE OF name, annotation, url, tags_text ON items
WHEN old.name IS NOT new.name OR old.annotation IS NOT new.annotation
  OR old.url IS NOT new.url OR old.tags_text IS NOT new.tags_text
BEGIN
    INSERT INTO items_fts(items_fts, rowid, name, annotation, url, tags_text)
    VALUES ('delete', old.id, old.name, COALESCE(old.annotation, ''), COALESCE(old.url, ''), old.tags_text);
    INSERT INTO items_fts(rowid, name, annotation, url, tags_text)
    VALUES (new.id, new.name, COALESCE(new.annotation, ''), COALESCE(new.url, ''), new.tags_text);
END;
