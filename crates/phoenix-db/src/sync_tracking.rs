//! Which items changed in Suzaku since they were last written back to the Eagle library
//! ("Sync to Eagle").
//!
//! `eagle_dirty` holds one row per item whose Eagle-visible state may have changed; database
//! triggers fill it, whichever process writes (desktop, daemon, CLI, undo). The sync reads it,
//! compares each listed item with the file Eagle has, writes what differs and removes the row. A
//! row means "worth a look", not "differs": the Eagle → Suzaku sync's own writes land here too, and
//! the comparison drops those without touching Eagle's files.
//!
//! It is created idempotently on every open (not as a numbered migration, so it cannot collide
//! with other schema work) and is cheap: a single catalog read when it already exists. Edits made
//! before the triggers existed are caught once by [`seed_dirty_from_history`], which the first sync
//! runs; what only a comparison can catch (a tag removed, an item moved between folders, both
//! before tracking) needs the sync's *full* mode.
//!
//! Incoming adoption also needs the local changes that cannot be read from the current
//! assignments. `eagle_tag_edits` and `eagle_folder_edits` hold one row per confirmed tag or
//! folder membership the user added (`added=1`) or removed (`added=0`) since Eagle last
//! agreed, including changes made by undo; opposite changes cancel. A row expires when an
//! adoption reads an Eagle list that already agrees with it, or when Sync to Eagle writes
//! (or finds equal) the item and drains its queue entry, so later Eagle edits win again.
//! The importing transaction sets and clears its own marker (`eagle_importing`) so rewriting
//! join rows neither creates an edit row nor queues the item. (Field changes Eagle made can
//! still queue it; the comparison drops those.)
//!
//! Upgrading drops rows that disagree with the current assignments and seeds add rows for
//! the items still queued (see [`reconcile_relation_edits`]). Removals made before tracking
//! existed, or while an older binary had replaced the triggers, cannot be inferred: the first
//! adoption after the upgrade lets Eagle's list win for those.
//!
//! Binaries that predate relation tracking accept any trigger set named as below with
//! `eagle_dirty_version` 2, so that key stays 2 and [`RELATION_KEY`] versions the relation
//! triggers separately. A higher value of either key comes from a newer binary and is never
//! downgraded. An older binary's import does not set the marker and its sync does not clear
//! edit rows, so both leave rows that agree with Eagle. They expire at the next adoption here
//! unless Eagle changes the same relation again first.
//!
//! Item *insertions* of Eagle's own items (`eagle_extra_json` set, tags with source
//! `eagle-import`) are not marked. Only an exclusive fresh import may suspend the triggers.
//!
//! The first edit queues the item. Repeated edits need no timestamp updates. Sync's own
//! connection checks SQLite's data_version under BEGIN IMMEDIATE before removing entries.
//! A concurrent edit either changes that version first or creates a new entry afterwards.

use phoenix_core::{PhoenixError, Result};
use rusqlite::{Connection, OptionalExtension};

const NOW: &str = "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)";

/// `schema_meta` key set once [`seed_dirty_from_history`] ran.
pub const SEEDED_KEY: &str = "eagle_dirty_seeded";

const TRIGGER_NAMES: &[&str] = &[
    "eagle_dirty_items_update",
    "eagle_dirty_items_insert",
    "eagle_dirty_items_delete",
    "eagle_dirty_tags_insert",
    "eagle_dirty_tags_delete",
    "eagle_dirty_tags_update",
    "eagle_dirty_folders_insert",
    "eagle_dirty_folders_delete",
    "eagle_dirty_tag_rename",
];

fn storage(context: &str, e: rusqlite::Error) -> PhoenixError {
    PhoenixError::Storage(format!("{context}: {e}"))
}

/// `schema_meta` key holding the version of the relation triggers and tables.
pub const RELATION_KEY: &str = "eagle_relation_tracking";
const RELATION_VERSION: i64 = 1;

fn installed(conn: &Connection) -> Result<bool> {
    let stored: Option<i64> = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM schema_meta WHERE key=?1",
            [RELATION_KEY],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| storage("read relation tracking version", e))?;
    if stored.is_some_and(|v| v > RELATION_VERSION) {
        return Ok(true);
    }
    // A later binary that raised `eagle_dirty_version` owns the triggers. Only the unreleased
    // version 3 that kept removals in `eagle_removed_tags` is upgraded (moved) here.
    let newer: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM schema_meta
                             WHERE key='eagle_dirty_version' AND CAST(value AS INTEGER) > 2)
                AND NOT EXISTS (SELECT 1 FROM sqlite_master
                                 WHERE type='table' AND name='eagle_removed_tags')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| storage("read sync tracking version", e))?;
    if newer {
        return Ok(true);
    }
    // An older binary may have reinstalled triggers under the same names: check the bodies.
    conn.query_row(
        "SELECT COUNT(*) = ?10
              AND ?11
              AND EXISTS (SELECT 1 FROM schema_meta WHERE key='eagle_dirty_version' AND value='2')
              AND (SELECT sql FROM sqlite_master WHERE type='trigger' AND name='eagle_dirty_tags_delete')
                  LIKE '%eagle_tag_edits%'
              AND (SELECT sql FROM sqlite_master WHERE type='trigger' AND name='eagle_dirty_folders_delete')
                  LIKE '%eagle_folder_edits%'
         FROM sqlite_master WHERE type='trigger' AND name IN (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        rusqlite::params![
            TRIGGER_NAMES[0],
            TRIGGER_NAMES[1],
            TRIGGER_NAMES[2],
            TRIGGER_NAMES[3],
            TRIGGER_NAMES[4],
            TRIGGER_NAMES[5],
            TRIGGER_NAMES[6],
            TRIGGER_NAMES[7],
            TRIGGER_NAMES[8],
            TRIGGER_NAMES.len() as i64,
            stored == Some(RELATION_VERSION),
        ],
        |r| r.get::<_, Option<bool>>(0).map(|v| v.unwrap_or(false)),
    )
    .map_err(|e| storage("look for sync tracking", e))
}

/// Install or upgrade the triggers together, keeping queued changes intact.
pub fn ensure(conn: &Connection) -> Result<()> {
    if installed(conn)? {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| storage("begin sync tracking upgrade", e))?;
    if installed(&tx)? {
        return Ok(());
    }
    drop_triggers(&tx)?;
    let tag_added = |row: &str| {
        format!(
            "INSERT INTO eagle_tag_edits(item_id,tag_id,added)
             SELECT {row}.item_id, {row}.tag_id, 1
             WHERE EXISTS (SELECT 1 FROM items WHERE id={row}.item_id)
               AND EXISTS (SELECT 1 FROM tags WHERE id={row}.tag_id)
             ON CONFLICT DO NOTHING;
             DELETE FROM eagle_tag_edits
             WHERE item_id={row}.item_id AND tag_id={row}.tag_id AND added=0;"
        )
    };
    let tag_removed = |row: &str| {
        format!(
            "INSERT INTO eagle_tag_edits(item_id,tag_id,added)
             SELECT {row}.item_id, {row}.tag_id, 0
             WHERE EXISTS (SELECT 1 FROM items WHERE id={row}.item_id)
               AND EXISTS (SELECT 1 FROM tags WHERE id={row}.tag_id)
             ON CONFLICT DO NOTHING;
             DELETE FROM eagle_tag_edits
             WHERE item_id={row}.item_id AND tag_id={row}.tag_id AND added=1;"
        )
    };
    // In the update trigger each half applies only to a confirmed side.
    let only = |cond: &str, body: String| {
        body.replace("WHERE EXISTS", &format!("WHERE {cond} AND EXISTS"))
            .replace("AND added=", &format!("AND {cond} AND added="))
    };
    let tag_added_new = tag_added("new");
    let tag_removed_old = tag_removed("old");
    let tag_removed_old_if = only("old.suggested=0", tag_removed("old"));
    let tag_added_new_if = only("new.suggested=0", tag_added("new"));
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS eagle_dirty (
             item_id INTEGER PRIMARY KEY,
             at_ms INTEGER NOT NULL
         ) WITHOUT ROWID;

         CREATE TABLE IF NOT EXISTS eagle_deleted_versions (
             eagle_id TEXT PRIMARY KEY,
             item_id INTEGER NOT NULL,
             stamp INTEGER
         ) WITHOUT ROWID;

         -- Only local differences need storage. Keep these separate from eagle_dirty:
         -- outgoing previews may drain that queue without changing incoming ownership.
         CREATE TABLE IF NOT EXISTS eagle_tag_edits (
             item_id INTEGER REFERENCES items(id) ON DELETE CASCADE,
             tag_id INTEGER REFERENCES tags(id) ON DELETE CASCADE,
             added INTEGER NOT NULL,
             PRIMARY KEY(item_id, tag_id)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS eagle_tag_edits_by_tag ON eagle_tag_edits(tag_id);
         CREATE TABLE IF NOT EXISTS eagle_folder_edits (
             item_id INTEGER REFERENCES items(id) ON DELETE CASCADE,
             folder_id INTEGER REFERENCES folders(id) ON DELETE CASCADE,
             added INTEGER NOT NULL,
             PRIMARY KEY(item_id, folder_id)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS eagle_folder_edits_by_folder ON eagle_folder_edits(folder_id);

         -- The mobile tombstone only knows when Suzaku deleted the item.
         -- Keep the last Eagle version we actually read, including for a
         -- deletion made by a daemon or a second desktop process.
         CREATE TRIGGER IF NOT EXISTS eagle_dirty_items_delete
         BEFORE DELETE ON items
         BEGIN
             INSERT INTO eagle_deleted_versions (eagle_id, item_id, stamp)
             VALUES (old.eagle_id, old.id,
                 CASE WHEN json_valid(old.eagle_extra_json)
                      THEN CASE WHEN json_type(old.eagle_extra_json, '$.lastModified') = 'integer'
                                THEN json_extract(old.eagle_extra_json, '$.lastModified') END END)
             ON CONFLICT(eagle_id) DO UPDATE SET item_id = excluded.item_id, stamp = excluded.stamp;
         END;

         CREATE TRIGGER IF NOT EXISTS eagle_dirty_items_update
         AFTER UPDATE OF name, ext, size_bytes, width, height, duration_ms, rating, url,
                         annotation, trashed_at_ms ON items
         WHEN old.name IS NOT new.name OR old.ext IS NOT new.ext
           OR old.size_bytes IS NOT new.size_bytes OR old.width IS NOT new.width
           OR old.height IS NOT new.height OR old.duration_ms IS NOT new.duration_ms
           OR old.rating IS NOT new.rating OR old.url IS NOT new.url
           OR old.annotation IS NOT new.annotation
           OR (old.trashed_at_ms IS NULL) IS NOT (new.trashed_at_ms IS NULL)
         BEGIN
             INSERT INTO eagle_dirty (item_id, at_ms) VALUES (new.id, {NOW})
             ON CONFLICT(item_id) DO NOTHING;
         END;

         CREATE TRIGGER IF NOT EXISTS eagle_dirty_items_insert
         AFTER INSERT ON items WHEN new.eagle_extra_json IS NULL
         BEGIN
             INSERT INTO eagle_dirty (item_id, at_ms) VALUES (new.id, {NOW})
             ON CONFLICT(item_id) DO NOTHING;
         END;

         CREATE TRIGGER IF NOT EXISTS eagle_dirty_tags_insert
         AFTER INSERT ON item_tags WHEN new.suggested = 0
           AND NOT EXISTS (SELECT 1 FROM schema_meta WHERE key='eagle_importing')
         BEGIN
             INSERT INTO eagle_dirty (item_id, at_ms)
             SELECT new.item_id, {NOW} WHERE new.source != 'eagle-import'
             ON CONFLICT(item_id) DO NOTHING;
             {tag_added_new}
         END;

         CREATE TRIGGER IF NOT EXISTS eagle_dirty_tags_delete
         AFTER DELETE ON item_tags WHEN old.suggested = 0
           AND NOT EXISTS (SELECT 1 FROM schema_meta WHERE key='eagle_importing')
         BEGIN
             INSERT INTO eagle_dirty (item_id, at_ms) VALUES (old.item_id, {NOW})
             ON CONFLICT(item_id) DO NOTHING;
             {tag_removed_old}
         END;

         -- Confirming a suggestion adds the tag for Eagle; withdrawing it removes it.
         CREATE TRIGGER IF NOT EXISTS eagle_dirty_tags_update
         AFTER UPDATE OF suggested, tag_id ON item_tags
         WHEN (old.suggested IS NOT new.suggested OR old.tag_id IS NOT new.tag_id)
           AND NOT EXISTS (SELECT 1 FROM schema_meta WHERE key='eagle_importing')
         BEGIN
             INSERT INTO eagle_dirty (item_id, at_ms) VALUES (new.item_id, {NOW})
             ON CONFLICT(item_id) DO NOTHING;
             {tag_removed_old_if}
             {tag_added_new_if}
         END;

         CREATE TRIGGER IF NOT EXISTS eagle_dirty_folders_insert
         AFTER INSERT ON item_folders
         WHEN NOT EXISTS (SELECT 1 FROM schema_meta WHERE key='eagle_importing')
         BEGIN
             INSERT INTO eagle_dirty (item_id, at_ms) VALUES (new.item_id, {NOW})
             ON CONFLICT(item_id) DO NOTHING;
             -- Opposite changes cancel, including a full row rewrite or undo.
             INSERT INTO eagle_folder_edits(item_id,folder_id,added)
             SELECT new.item_id, new.folder_id, 1
             WHERE EXISTS (SELECT 1 FROM items WHERE id=new.item_id)
               AND EXISTS (SELECT 1 FROM folders WHERE id=new.folder_id)
             ON CONFLICT DO NOTHING;
             DELETE FROM eagle_folder_edits
             WHERE item_id=new.item_id AND folder_id=new.folder_id AND added=0;
         END;

         CREATE TRIGGER IF NOT EXISTS eagle_dirty_folders_delete
         AFTER DELETE ON item_folders
         WHEN NOT EXISTS (SELECT 1 FROM schema_meta WHERE key='eagle_importing')
         BEGIN
             INSERT INTO eagle_dirty (item_id, at_ms) VALUES (old.item_id, {NOW})
             ON CONFLICT(item_id) DO NOTHING;
             INSERT INTO eagle_folder_edits(item_id,folder_id,added)
             SELECT old.item_id, old.folder_id, 0
             WHERE EXISTS (SELECT 1 FROM items WHERE id=old.item_id)
               AND EXISTS (SELECT 1 FROM folders WHERE id=old.folder_id)
             ON CONFLICT DO NOTHING;
             DELETE FROM eagle_folder_edits
             WHERE item_id=old.item_id AND folder_id=old.folder_id AND added=1;
         END;

         CREATE TRIGGER IF NOT EXISTS eagle_dirty_tag_rename
         AFTER UPDATE OF name ON tags WHEN old.name IS NOT new.name
         BEGIN
             INSERT INTO eagle_dirty (item_id, at_ms)
             SELECT item_id, {NOW} FROM item_tags WHERE tag_id = new.id AND suggested = 0
             ON CONFLICT(item_id) DO NOTHING;
         END;
         INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('eagle_dirty_version', '2');"
    ))
    .map_err(|e| storage("create sync tracking", e))?;
    reconcile_relation_edits(&tx)?;
    tx.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, ?2)",
        rusqlite::params![RELATION_KEY, RELATION_VERSION.to_string()],
    )
    .map_err(|e| storage("record relation tracking version", e))?;
    tx.commit()
        .map_err(|e| storage("commit sync tracking upgrade", e))
}

/// Drops the triggers (not the table), for a bulk write that would mark every row.
pub(crate) fn drop_triggers(conn: &Connection) -> Result<()> {
    let sql: String = TRIGGER_NAMES
        .iter()
        .map(|n| format!("DROP TRIGGER IF EXISTS {n};"))
        .collect();
    conn.execute_batch(&sql)
        .map_err(|e| storage("drop sync tracking", e))
}

/// Bring the relation edit rows in line with the current assignments, after a first install
/// or after an older binary maintained the joins without them. An item still queued for Sync
/// to Eagle may carry additions Eagle lacks: seed an add row for each of its confirmed tags not
/// imported from Eagle and each of its Eagle folder memberships. Before the first sync seeded
/// the queue ([`SEEDED_KEY`]), every such tag is a candidate, as that seed will queue it. An
/// add row only keeps the relation until Eagle has it or Sync to Eagle writes the item.
fn reconcile_relation_edits(conn: &Connection) -> Result<()> {
    let has_v3_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='eagle_removed_tags')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| storage("look for removed tag table", e))?;
    if has_v3_table {
        conn.execute_batch(
            "INSERT OR IGNORE INTO eagle_tag_edits(item_id, tag_id, added)
             SELECT item_id, tag_id, 0 FROM eagle_removed_tags;
             DROP TABLE eagle_removed_tags;",
        )
        .map_err(|e| storage("move removed tags", e))?;
    }
    conn.execute_batch(
        "DELETE FROM eagle_tag_edits
         WHERE added != EXISTS (SELECT 1 FROM item_tags a
                                WHERE a.item_id=eagle_tag_edits.item_id
                                  AND a.tag_id=eagle_tag_edits.tag_id AND a.suggested=0);
         DELETE FROM eagle_folder_edits
         WHERE added != EXISTS (SELECT 1 FROM item_folders m
                                WHERE m.item_id=eagle_folder_edits.item_id
                                  AND m.folder_id=eagle_folder_edits.folder_id);
         INSERT OR IGNORE INTO eagle_tag_edits(item_id, tag_id, added)
         SELECT item_id, tag_id, 1 FROM item_tags
         WHERE suggested=0 AND source != 'eagle-import'
           AND (item_id IN (SELECT item_id FROM eagle_dirty)
                OR NOT EXISTS (SELECT 1 FROM schema_meta WHERE key='eagle_dirty_seeded'));
         INSERT OR IGNORE INTO eagle_folder_edits(item_id, folder_id, added)
         SELECT m.item_id, m.folder_id, 1 FROM item_folders m
           JOIN folders f ON f.id=m.folder_id AND f.eagle_id IS NOT NULL
         WHERE m.item_id IN (SELECT item_id FROM eagle_dirty);",
    )
    .map_err(|e| storage("reconcile relation edits", e))
}

/// After Sync to Eagle wrote these items (or found Eagle already equal) and drained their
/// queue entries, Eagle holds every pending relation edit: let later Eagle edits win.
/// Items still queued keep their rows.
pub fn clear_synced_relations(conn: &Connection, items: &[i64]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let tracked: bool = conn
        .query_row(
            "SELECT COUNT(*) = 2 FROM sqlite_master WHERE type='table'
               AND name IN ('eagle_tag_edits', 'eagle_folder_edits')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| storage("look for relation edits", e))?;
    if !tracked {
        return Ok(());
    }
    let json = serde_json::to_string(items).map_err(|e| PhoenixError::Storage(e.to_string()))?;
    for table in ["eagle_tag_edits", "eagle_folder_edits"] {
        conn.prepare_cached(&format!(
            "DELETE FROM {table}
              WHERE item_id IN (SELECT value FROM json_each(?1))
                AND item_id NOT IN (SELECT item_id FROM eagle_dirty)"
        ))
        .and_then(|mut s| s.execute([&json]))
        .map_err(|e| storage("clear synced relation edits", e))?;
    }
    Ok(())
}

/// Marks the items Suzaku already knew were edited before tracking started: those with a name,
/// rating, note, URL, trash or comment change (`suzaku_edited` bits 1–16 and 64, as Sync to
/// Eagle selects them) and those carrying a tag that did not come
/// from the Eagle import. Runs once (see [`SEEDED_KEY`]); returns the number of rows added.
pub fn seed_dirty_from_history(conn: &Connection) -> Result<usize> {
    ensure(conn)?;
    let done: bool = conn
        .query_row(
            "SELECT 1 FROM schema_meta WHERE key = ?1",
            [SEEDED_KEY],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if done {
        return Ok(0);
    }
    let added = conn
        .execute(
            &format!(
                "INSERT OR IGNORE INTO eagle_dirty (item_id, at_ms)
                 SELECT id, {NOW} FROM items WHERE suzaku_edited & 95 != 0
                 UNION
                 SELECT DISTINCT item_id, {NOW} FROM item_tags
                  WHERE suggested = 0 AND source != 'eagle-import'"
            ),
            [],
        )
        .map_err(|e| storage("seed sync tracking", e))?;
    conn.execute(
        "INSERT OR REPLACE INTO schema_meta (key, value) VALUES (?1, '1')",
        [SEEDED_KEY],
    )
    .map_err(|e| storage("record sync tracking seed", e))?;
    Ok(added)
}

/// Marks every item (the sync's full mode).
pub fn mark_all(conn: &Connection) -> Result<usize> {
    conn.execute(
        &format!("INSERT OR REPLACE INTO eagle_dirty (item_id, at_ms) SELECT id, {NOW} FROM items"),
        [],
    )
    .map_err(|e| storage("mark every item", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;

    fn db() -> PhoenixDb {
        let db = PhoenixDb::open_in_memory().unwrap();
        let c = db.conn();
        c.execute_batch(
            "INSERT INTO tags (id, name) VALUES (1, 'cat'), (2, 'dog');
             INSERT INTO folders (id, name) VALUES (1, 'F');
             INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text, eagle_extra_json)
             VALUES (1, 'E1', 'one', 'png', 'image', 1, 1, '', '{}'), (2, 'E2', 'two', 'png', 'image', 1, 1, '', '{}');",
        )
        .unwrap();
        c.execute("DELETE FROM eagle_dirty", []).unwrap();
        db
    }

    fn dirty(db: &PhoenixDb) -> Vec<i64> {
        let mut s = db
            .conn()
            .prepare("SELECT item_id FROM eagle_dirty ORDER BY 1")
            .unwrap();
        s.query_map([], |r| r.get(0)).unwrap().flatten().collect()
    }

    fn clear(db: &PhoenixDb) {
        db.conn().execute("DELETE FROM eagle_dirty", []).unwrap();
    }

    #[test]
    fn eagle_visible_edits_mark_the_item_and_unrelated_ones_do_not() {
        let db = db();
        let c = db.conn();
        c.execute("UPDATE items SET favourite = 1, seen = 1 WHERE id = 1", [])
            .unwrap();
        assert!(
            dirty(&db).is_empty(),
            "favourite and seen are not Eagle fields"
        );
        c.execute("UPDATE items SET rating = 3 WHERE id = 1", [])
            .unwrap();
        assert_eq!(dirty(&db), vec![1]);
        clear(&db);
        c.execute("UPDATE items SET name = 'one' WHERE id = 1", [])
            .unwrap();
        assert!(
            dirty(&db).is_empty(),
            "an update that changes nothing marks nothing"
        );
        c.execute("UPDATE items SET trashed_at_ms = 5 WHERE id = 2", [])
            .unwrap();
        assert_eq!(dirty(&db), vec![2]);
    }

    #[test]
    fn tags_and_folders_mark_but_eagle_imported_tags_and_suggestions_do_not() {
        let db = db();
        let c = db.conn();
        c.execute("INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES (1, 1, 0, 'eagle-import', 1)", []).unwrap();
        c.execute("INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES (1, 2, 1, 'ai:x', 1)", []).unwrap();
        assert!(dirty(&db).is_empty());
        c.execute("INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES (2, 1, 0, 'user', 1)", []).unwrap();
        assert_eq!(dirty(&db), vec![2]);
        clear(&db);
        // Accepting a suggestion, removing a tag, filing into a folder, renaming a tag.
        c.execute(
            "UPDATE item_tags SET suggested = 0 WHERE item_id = 1 AND tag_id = 2",
            [],
        )
        .unwrap();
        assert_eq!(dirty(&db), vec![1]);
        clear(&db);
        c.execute("DELETE FROM item_tags WHERE item_id = 1 AND tag_id = 1", [])
            .unwrap();
        assert_eq!(dirty(&db), vec![1]);
        clear(&db);
        c.execute(
            "INSERT INTO item_folders (item_id, folder_id, position) VALUES (2, 1, 0)",
            [],
        )
        .unwrap();
        assert_eq!(dirty(&db), vec![2]);
        clear(&db);
        c.execute("UPDATE tags SET name = 'kitten' WHERE id = 1", [])
            .unwrap();
        assert_eq!(
            dirty(&db),
            vec![2],
            "every item that carries the renamed tag"
        );
    }

    fn edits(db: &PhoenixDb, table: &str) -> Vec<(i64, i64, i64)> {
        db.conn()
            .prepare(&format!("SELECT * FROM {table} ORDER BY 1, 2"))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn re_adopt_tracking_survives_queue_drain_and_cancels_on_undo() {
        let db = db();
        let c = db.conn();
        let counts = || {
            (
                edits(&db, "eagle_tag_edits").len(),
                edits(&db, "eagle_folder_edits").len(),
            )
        };
        c.execute_batch(
            "INSERT INTO schema_meta VALUES ('eagle_importing', '1');
             INSERT INTO item_tags VALUES (1, 1, 0, 'eagle-import', 9, NULL);
             DELETE FROM schema_meta WHERE key='eagle_importing';
             INSERT INTO item_tags VALUES (1, 2, 1, 'ai:test', 10, NULL);
             DELETE FROM item_tags;
             INSERT INTO item_folders VALUES (1, 1, 42);",
        )
        .unwrap();
        clear(&db);
        assert_eq!(counts(), (1, 1), "rejecting a suggestion leaves no removal");
        assert_eq!(edits(&db, "eagle_tag_edits"), [(1, 1, 0)]);
        c.execute_batch(
            "INSERT INTO item_tags VALUES (1, 1, 0, 'eagle-import', 9, NULL);
             DELETE FROM item_folders;",
        )
        .unwrap();
        assert_eq!(counts(), (0, 0));
        c.execute_batch(
            "DELETE FROM item_tags;
             INSERT INTO item_folders VALUES (1, 1, 42);
             DELETE FROM tags;
             DELETE FROM folders;",
        )
        .unwrap();
        assert_eq!(counts(), (0, 0), "reused ids must not inherit edits");
    }

    #[test]
    fn confirming_and_withdrawing_a_tag_records_an_add_and_a_removal() {
        let db = db();
        let c = db.conn();
        c.execute_batch(
            "INSERT INTO item_tags VALUES (1, 1, 1, 'ai:test', 9, NULL);
             UPDATE item_tags SET suggested=0;",
        )
        .unwrap();
        assert_eq!(edits(&db, "eagle_tag_edits"), [(1, 1, 1)]);
        c.execute("UPDATE item_tags SET suggested=1", []).unwrap();
        assert!(edits(&db, "eagle_tag_edits").is_empty(), "the two cancel");
        c.execute_batch(
            "INSERT INTO schema_meta VALUES ('eagle_importing', '1');
             UPDATE item_tags SET suggested=0;
             DELETE FROM schema_meta WHERE key='eagle_importing';",
        )
        .unwrap();
        clear(&db);
        assert!(edits(&db, "eagle_tag_edits").is_empty());
        c.execute("UPDATE item_tags SET suggested=1", []).unwrap();
        assert_eq!(edits(&db, "eagle_tag_edits"), [(1, 1, 0)]);
        assert_eq!(dirty(&db), [1]);
    }

    #[test]
    fn an_import_rewrite_neither_records_edits_nor_queues_items() {
        let db = db();
        let c = db.conn();
        c.execute_batch(
            "INSERT INTO schema_meta VALUES ('eagle_importing', '1');
             INSERT INTO item_tags VALUES (1, 1, 0, 'eagle-import', 9, NULL);
             INSERT INTO item_tags VALUES (1, 2, 0, 'user', 9, NULL);
             INSERT INTO item_folders VALUES (1, 1, 0);
             DELETE FROM item_tags;
             DELETE FROM item_folders;
             DELETE FROM schema_meta WHERE key='eagle_importing';",
        )
        .unwrap();
        assert!(dirty(&db).is_empty());
        assert!(edits(&db, "eagle_tag_edits").is_empty());
        assert!(edits(&db, "eagle_folder_edits").is_empty());
    }

    #[test]
    fn an_older_trigger_set_is_replaced_and_its_stale_edits_reconciled() {
        let db = db();
        let c = db.conn();
        c.execute_batch(
            "INSERT INTO item_tags VALUES (1, 1, 0, 'user', 9, NULL);
             INSERT INTO schema_meta VALUES ('eagle_importing', '1');
             INSERT INTO item_tags VALUES (2, 2, 0, 'eagle-import', 9, NULL);
             DELETE FROM schema_meta WHERE key='eagle_importing';
             -- An older binary reinstalls its own triggers under the same names...
             DROP TRIGGER eagle_dirty_tags_delete;
             CREATE TRIGGER eagle_dirty_tags_delete AFTER DELETE ON item_tags BEGIN
                 INSERT INTO eagle_dirty VALUES (old.item_id, 1) ON CONFLICT DO NOTHING;
             END;
             -- ...and maintains the joins without edit rows.
             DELETE FROM item_tags WHERE item_id=1;
             INSERT INTO eagle_tag_edits VALUES (2, 2, 0);
             INSERT INTO item_tags VALUES (2, 1, 0, 'user', 9, NULL);
             DELETE FROM eagle_tag_edits WHERE item_id=2 AND tag_id=1;",
        )
        .unwrap();
        ensure(c).unwrap();
        assert_eq!(
            edits(&db, "eagle_tag_edits"),
            [(2, 1, 1)],
            "stale rows go and the user tag Eagle may lack is seeded"
        );
        c.execute("DELETE FROM item_tags WHERE item_id=2 AND tag_id=2", [])
            .unwrap();
        assert_eq!(edits(&db, "eagle_tag_edits"), [(2, 1, 1), (2, 2, 0)]);
        let version: String = c
            .query_row(
                "SELECT value FROM schema_meta WHERE key='eagle_dirty_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            version, "2",
            "older binaries keep accepting the trigger set"
        );
    }

    #[test]
    fn a_newer_relation_version_is_never_downgraded() {
        let db = db();
        let c = db.conn();
        c.execute_batch(
            "UPDATE schema_meta SET value='99' WHERE key='eagle_relation_tracking';
             DROP TRIGGER eagle_dirty_tag_rename;",
        )
        .unwrap();
        ensure(c).unwrap();
        let (triggers, version): (i64, String) = c
            .query_row(
                "SELECT (SELECT COUNT(*) FROM sqlite_master WHERE name='eagle_dirty_tag_rename'),
                        (SELECT value FROM schema_meta WHERE key='eagle_relation_tracking')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((triggers, version.as_str()), (0, "99"));
    }

    #[test]
    fn a_newer_dirty_version_is_never_downgraded() {
        let db = db();
        let c = db.conn();
        c.execute_batch(
            "UPDATE schema_meta SET value='3' WHERE key='eagle_dirty_version';
             DROP TRIGGER eagle_dirty_tag_rename;",
        )
        .unwrap();
        ensure(c).unwrap();
        let (triggers, version): (i64, String) = c
            .query_row(
                "SELECT (SELECT COUNT(*) FROM sqlite_master WHERE name='eagle_dirty_tag_rename'),
                        (SELECT value FROM schema_meta WHERE key='eagle_dirty_version')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((triggers, version.as_str()), (0, "3"));
    }

    #[test]
    fn the_unreleased_removed_tags_table_is_moved_into_tag_edits() {
        let db = db();
        let c = db.conn();
        c.execute_batch(
            "INSERT INTO item_tags VALUES (1, 1, 0, 'eagle-import', 9, NULL);
             DELETE FROM item_tags;
             DELETE FROM eagle_tag_edits;
             CREATE TABLE eagle_removed_tags (item_id INTEGER, tag_id INTEGER,
                                              PRIMARY KEY(item_id, tag_id)) WITHOUT ROWID;
             INSERT INTO eagle_removed_tags VALUES (1, 1);
             UPDATE schema_meta SET value='3' WHERE key='eagle_dirty_version';",
        )
        .unwrap();
        ensure(c).unwrap();
        assert_eq!(edits(&db, "eagle_tag_edits"), [(1, 1, 0)]);
        let (table, version): (bool, String) = c
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name='eagle_removed_tags'),
                        (SELECT value FROM schema_meta WHERE key='eagle_dirty_version')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((table, version.as_str()), (false, "2"));
    }

    #[test]
    fn sync_to_eagle_clears_the_edits_of_items_it_drained() {
        let db = db();
        let c = db.conn();
        c.execute_batch(
            "INSERT INTO item_tags VALUES (1, 1, 0, 'user', 9, NULL), (2, 1, 0, 'user', 9, NULL);
             INSERT INTO item_folders VALUES (1, 1, 0), (2, 1, 0);
             DELETE FROM eagle_dirty WHERE item_id=1;",
        )
        .unwrap();
        clear_synced_relations(c, &[1, 2]).unwrap();
        assert_eq!(edits(&db, "eagle_tag_edits"), [(2, 1, 1)]);
        assert_eq!(edits(&db, "eagle_folder_edits"), [(2, 1, 1)]);
    }

    #[test]
    fn confirmed_tags_coalesce_even_after_upgrading_an_existing_catalog() {
        let db = db();
        let c = db.conn();
        // Simulate the old trigger set with the same number of triggers.
        c.execute_batch(
            "DELETE FROM schema_meta WHERE key='eagle_dirty_version';
             DROP TRIGGER eagle_dirty_tags_insert;
             CREATE TRIGGER eagle_dirty_tags_insert AFTER INSERT ON item_tags BEGIN
                 INSERT INTO eagle_dirty VALUES (new.item_id, 99)
                 ON CONFLICT(item_id) DO UPDATE SET at_ms = excluded.at_ms;
             END;
             INSERT INTO eagle_dirty VALUES (1, 10);",
        )
        .unwrap();
        ensure(c).unwrap();
        let before = c.total_changes();
        c.execute_batch(
            "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
             VALUES (1, 1, 0, 'ai:local', 1), (1, 2, 0, 'ai:local', 1);",
        )
        .unwrap();
        assert_eq!(
            c.total_changes() - before,
            4,
            "only the two tag assignments and their add rows need writes"
        );
        assert_eq!(
            c.query_row("SELECT at_ms FROM eagle_dirty", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            10
        );
        clear(&db);
        c.execute("DELETE FROM item_tags WHERE item_id=1", [])
            .unwrap();
        assert_eq!(dirty(&db), [1]);
    }

    #[test]
    fn new_suzaku_items_are_marked_and_eagles_own_are_not() {
        let db = db();
        let c = db.conn();
        c.execute("INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text) VALUES (9, 'SZ9', 'new', 'png', 'image', 1, 1, '')", []).unwrap();
        assert_eq!(dirty(&db), vec![9]);
    }

    #[test]
    fn deletions_keep_the_imported_version_and_tolerate_unknown_or_invalid_metadata() {
        let db = db();
        let c = db.conn();
        c.execute_batch(
            r#"UPDATE items SET eagle_extra_json='{"lastModified":123}' WHERE id=1;
               UPDATE items SET eagle_extra_json='invalid' WHERE id=2;
               DELETE FROM items;"#,
        )
        .unwrap();
        let mut stmt = c
            .prepare("SELECT eagle_id, item_id, stamp FROM eagle_deleted_versions ORDER BY item_id")
            .unwrap();
        let versions: Vec<(String, i64, Option<i64>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            versions,
            [("E1".into(), 1, Some(123)), ("E2".into(), 2, None)]
        );
    }

    #[test]
    fn dropping_and_ensuring_again_restores_tracking_and_the_seed_runs_once() {
        let db = db();
        let c = db.conn();
        drop_triggers(c).unwrap();
        c.execute("UPDATE items SET rating = 4 WHERE id = 1", [])
            .unwrap();
        assert!(dirty(&db).is_empty());
        ensure(c).unwrap();
        c.execute("UPDATE items SET rating = 5 WHERE id = 2", [])
            .unwrap();
        assert_eq!(dirty(&db), vec![2]);
        clear(&db);
        // Edits from before tracking: item 1 carries a Suzaku-made change.
        c.execute("UPDATE items SET suzaku_edited = 2 WHERE id = 1", [])
            .unwrap();
        clear(&db);
        // (Item 2 was rated above, which the edit trigger recorded in `suzaku_edited`.)
        assert_eq!(seed_dirty_from_history(c).unwrap(), 2);
        assert_eq!(dirty(&db), vec![1, 2]);
        clear(&db);
        assert_eq!(seed_dirty_from_history(c).unwrap(), 0, "once");
        assert_eq!(mark_all(c).unwrap(), 2);
    }
}
