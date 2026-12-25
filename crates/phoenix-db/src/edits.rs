//! Per-item non-destructive image edits (`item_edits`, schema v7): orientation + crop.
//!
//! The table is sparse and keyed by item id; deleting an item removes its edit. An identity
//! edit is never stored, so "reset" is a plain delete.

use std::collections::HashMap;

use phoenix_core::{CropRect, ItemEdit, ItemId, PhoenixError, Result};
use rusqlite::{Connection, OptionalExtension, params};

fn storage(context: &str, e: rusqlite::Error) -> PhoenixError {
    PhoenixError::Storage(format!("{context}: {e}"))
}

fn row_to_edit(
    turns: i64,
    flip_h: i64,
    crop: (Option<i64>, Option<i64>, Option<i64>, Option<i64>),
) -> ItemEdit {
    let crop = match crop {
        (Some(x), Some(y), Some(w), Some(h)) if w > 0 && h > 0 => Some(CropRect {
            x: x.max(0) as u32,
            y: y.max(0) as u32,
            w: w as u32,
            h: h as u32,
        }),
        _ => None,
    };
    ItemEdit {
        turns: (turns.rem_euclid(4)) as u8,
        flip_h: flip_h != 0,
        crop,
    }
    .normalized()
}

/// The stored edit of `id`, or `None` when the item has none.
pub fn get_item_edit(conn: &Connection, id: ItemId) -> Result<Option<ItemEdit>> {
    conn.query_row(
        "SELECT turns, flip_h, crop_x, crop_y, crop_w, crop_h FROM item_edits WHERE item_id = ?1",
        [id.0],
        |r| {
            Ok(row_to_edit(
                r.get(0)?,
                r.get(1)?,
                (r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
            ))
        },
    )
    .optional()
    .map_err(|e| storage("read item edit", e))
}

/// The stored edits of `ids` in one statement, keyed by item. Items without an edit are absent.
/// Same values as [`get_item_edit`] per id (no identity filtering), for callers that hydrate a
/// whole page of items at once.
pub fn get_item_edits(conn: &Connection, ids: &[ItemId]) -> Result<HashMap<ItemId, ItemEdit>> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    // A JSON array keeps any page size under SQLite's bound-variable limit.
    let encoded = serde_json::to_string(&ids.iter().map(|id| id.0).collect::<Vec<_>>())
        .map_err(|e| PhoenixError::Storage(format!("encode item ids: {e}")))?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT item_id, turns, flip_h, crop_x, crop_y, crop_w, crop_h FROM item_edits
             WHERE item_id IN (SELECT value FROM json_each(?1))",
        )
        .map_err(|e| storage("prepare item edits batch", e))?;
    let rows = stmt
        .query_map([encoded], |r| {
            Ok((
                ItemId(r.get::<_, u32>(0)?),
                row_to_edit(
                    r.get(1)?,
                    r.get(2)?,
                    (r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?),
                ),
            ))
        })
        .map_err(|e| storage("read item edits batch", e))?;
    for row in rows {
        let (id, edit) = row.map_err(|e| storage("read item edit row", e))?;
        out.insert(id, edit);
    }
    Ok(out)
}

/// Every stored edit. Sparse (only edited items), so this is cheap even for huge libraries.
pub fn all_item_edits(conn: &Connection) -> Result<HashMap<ItemId, ItemEdit>> {
    let mut stmt = conn
        .prepare("SELECT item_id, turns, flip_h, crop_x, crop_y, crop_w, crop_h FROM item_edits")
        .map_err(|e| storage("prepare item edits", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                ItemId(r.get::<_, u32>(0)?),
                row_to_edit(
                    r.get(1)?,
                    r.get(2)?,
                    (r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?),
                ),
            ))
        })
        .map_err(|e| storage("read item edits", e))?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, edit) = row.map_err(|e| storage("read item edit row", e))?;
        if !edit.is_identity() {
            out.insert(id, edit);
        }
    }
    Ok(out)
}

/// Stores `edit` for `id`; an identity edit removes the row instead. A missing item (no `items`
/// row) is an error from the foreign key, so edits can never dangle.
pub fn set_item_edit(conn: &Connection, id: ItemId, edit: ItemEdit, now_ms: i64) -> Result<()> {
    let edit = edit.normalized();
    if edit == ItemEdit::default() {
        return clear_item_edit(conn, id);
    }
    let crop = edit.crop;
    conn.execute(
        "INSERT INTO item_edits
             (item_id, turns, flip_h, crop_x, crop_y, crop_w, crop_h, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(item_id) DO UPDATE SET
             turns = excluded.turns,
             flip_h = excluded.flip_h,
             crop_x = excluded.crop_x,
             crop_y = excluded.crop_y,
             crop_w = excluded.crop_w,
             crop_h = excluded.crop_h,
             updated_at_ms = excluded.updated_at_ms",
        params![
            id.0,
            i64::from(edit.turns),
            i64::from(edit.flip_h),
            crop.map(|c| i64::from(c.x)),
            crop.map(|c| i64::from(c.y)),
            crop.map(|c| i64::from(c.w)),
            crop.map(|c| i64::from(c.h)),
            now_ms,
        ],
    )
    .map(|_| ())
    .map_err(|e| storage("write item edit", e))
}

/// Removes the edit of `id` (no-op when there is none).
pub fn clear_item_edit(conn: &Connection, id: ItemId) -> Result<()> {
    conn.execute("DELETE FROM item_edits WHERE item_id = ?1", [id.0])
        .map(|_| ())
        .map_err(|e| storage("clear item edit", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;
    use crate::schema::{
        MIGRATION_0001_INIT, SCHEMA_VERSION, configure_connection, run_migrations,
    };

    fn db_with_items(ids: &[u32]) -> PhoenixDb {
        let db = PhoenixDb::open_in_memory().expect("db");
        for id in ids {
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                     VALUES (?1, ?2, 'n', 'png', 'image', 0, 0, '')",
                    params![id, format!("E{id}")],
                )
                .expect("insert item");
        }
        db
    }

    fn crop() -> CropRect {
        CropRect {
            x: 1000,
            y: 2000,
            w: 30_000,
            h: 40_000,
        }
    }

    #[test]
    fn batched_edits_match_the_single_item_lookup() {
        let db = db_with_items(&[1, 2, 3, 4]);
        let rotate = ItemEdit {
            turns: 1,
            flip_h: false,
            crop: None,
        };
        let cropped = ItemEdit {
            turns: 0,
            flip_h: true,
            crop: Some(crop()),
        };
        set_item_edit(db.conn(), ItemId(1), rotate, 10).expect("edit 1");
        set_item_edit(db.conn(), ItemId(3), cropped, 10).expect("edit 3");
        let ids = [ItemId(1), ItemId(2), ItemId(3), ItemId(99)];
        let batch = get_item_edits(db.conn(), &ids).expect("batch");
        assert_eq!(batch.len(), 2);
        for id in ids {
            assert_eq!(
                batch.get(&id).copied(),
                get_item_edit(db.conn(), id).expect("single"),
                "{id:?}"
            );
        }
        assert!(get_item_edits(db.conn(), &[]).expect("empty").is_empty());
    }

    #[test]
    fn fresh_database_has_the_table_at_the_current_version() {
        let db = db_with_items(&[]);
        let version: u32 = db
            .conn()
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        db.conn()
            .query_row("SELECT COUNT(*) FROM item_edits", [], |r| {
                r.get::<_, i64>(0)
            })
            .expect("table exists");
    }

    #[test]
    fn upgrading_a_v6_database_adds_only_the_item_edits_table() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        for sql in [
            MIGRATION_0001_INIT,
            crate::schema::MIGRATION_0002_SORT_INDEXES,
            crate::schema::MIGRATION_0003_DELETED_ITEMS,
            crate::schema::MIGRATION_0004_PERF_INDEXES,
            crate::schema::MIGRATION_0005_FILTER_INDEXES,
        ] {
            conn.execute_batch(sql).expect("migration");
        }
        crate::schema::apply_0006_suzaku_edited(&conn).expect("0006");
        conn.execute_batch("PRAGMA user_version = 6;").expect("v6");
        assert!(
            conn.query_row("SELECT 1 FROM item_edits", [], |r| r.get::<_, i64>(0))
                .is_err(),
            "no edits table at v6"
        );
        run_migrations(&mut conn).expect("upgrade 6 -> 7");
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        conn.query_row("SELECT COUNT(*) FROM item_edits", [], |r| {
            r.get::<_, i64>(0)
        })
        .expect("item_edits exists");
    }

    #[test]
    fn upgrading_a_v5_database_runs_both_v6_and_v7_migrations_and_keeps_existing_rows() {
        let mut conn = Connection::open_in_memory().expect("open");
        configure_connection(&conn).expect("configure");
        // A v5 database: the first five migrations applied, no item_edits table.
        conn.execute_batch(MIGRATION_0001_INIT).expect("0001");
        conn.execute_batch(crate::schema::MIGRATION_0002_SORT_INDEXES)
            .expect("0002");
        conn.execute_batch(crate::schema::MIGRATION_0003_DELETED_ITEMS)
            .expect("0003");
        conn.execute_batch(crate::schema::MIGRATION_0004_PERF_INDEXES)
            .expect("0004");
        conn.execute_batch(crate::schema::MIGRATION_0005_FILTER_INDEXES)
            .expect("0005");
        conn.execute_batch("PRAGMA user_version = 5;").expect("v5");
        conn.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
             VALUES (1, 'E1', 'kept', 'png', 'image', 0, 0, '')",
            [],
        )
        .expect("item");
        assert!(
            conn.query_row("SELECT 1 FROM item_edits", [], |r| r.get::<_, i64>(0))
                .is_err(),
            "no edits table before the upgrade"
        );

        run_migrations(&mut conn).expect("upgrade");

        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("version");
        assert_eq!(version, SCHEMA_VERSION);
        let name: String = conn
            .query_row("SELECT name FROM items WHERE id = 1", [], |r| r.get(0))
            .expect("item kept");
        assert_eq!(name, "kept");
        // Migration 0006 (suzaku_edited) and 0007 (item_edits) both applied.
        conn.query_row("SELECT suzaku_edited FROM items WHERE id = 1", [], |r| {
            r.get::<_, i64>(0)
        })
        .expect("0006 added items.suzaku_edited");
        conn.query_row("SELECT COUNT(*) FROM item_edits", [], |r| {
            r.get::<_, i64>(0)
        })
        .expect("0007 added item_edits");
        set_item_edit(
            &conn,
            ItemId(1),
            ItemEdit {
                turns: 1,
                ..ItemEdit::default()
            },
            5,
        )
        .expect("edit works after upgrade");
    }

    #[test]
    fn edit_round_trips_and_overwrites() {
        let db = db_with_items(&[1]);
        let conn = db.conn();
        assert_eq!(get_item_edit(conn, ItemId(1)).expect("get"), None);
        let edit = ItemEdit {
            turns: 3,
            flip_h: true,
            crop: Some(crop()),
        };
        set_item_edit(conn, ItemId(1), edit, 10).expect("set");
        assert_eq!(get_item_edit(conn, ItemId(1)).expect("get"), Some(edit));
        let flipped_only = ItemEdit {
            turns: 0,
            flip_h: true,
            crop: None,
        };
        set_item_edit(conn, ItemId(1), flipped_only, 11).expect("overwrite");
        assert_eq!(
            get_item_edit(conn, ItemId(1)).expect("get"),
            Some(flipped_only)
        );
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM item_edits", [], |r| r.get(0))
            .expect("count");
        assert_eq!(n, 1, "an overwrite keeps a single row");
    }

    #[test]
    fn an_identity_edit_is_never_stored_and_clears_the_row() {
        let db = db_with_items(&[1]);
        let conn = db.conn();
        set_item_edit(
            conn,
            ItemId(1),
            ItemEdit {
                turns: 2,
                ..ItemEdit::default()
            },
            1,
        )
        .expect("set");
        assert!(get_item_edit(conn, ItemId(1)).expect("get").is_some());
        set_item_edit(conn, ItemId(1), ItemEdit::default(), 2).expect("reset");
        assert_eq!(get_item_edit(conn, ItemId(1)).expect("get"), None);
        // A full-frame crop with turns 4 normalizes to identity too.
        set_item_edit(
            conn,
            ItemId(1),
            ItemEdit {
                turns: 4,
                flip_h: false,
                crop: Some(CropRect::FULL),
            },
            3,
        )
        .expect("noop");
        assert_eq!(get_item_edit(conn, ItemId(1)).expect("get"), None);
    }

    #[test]
    fn all_item_edits_lists_only_edited_items() {
        let db = db_with_items(&[1, 2, 3]);
        let conn = db.conn();
        let edit = ItemEdit {
            turns: 1,
            flip_h: false,
            crop: None,
        };
        set_item_edit(conn, ItemId(1), edit, 1).expect("set 1");
        set_item_edit(conn, ItemId(3), edit.flip_horizontal(), 1).expect("set 3");
        let all = all_item_edits(conn).expect("all");
        assert_eq!(all.len(), 2);
        assert_eq!(all.get(&ItemId(1)), Some(&edit));
        assert!(!all.contains_key(&ItemId(2)));
    }

    #[test]
    fn deleting_an_item_removes_its_edit() {
        let db = db_with_items(&[1, 2]);
        let conn = db.conn();
        let edit = ItemEdit {
            turns: 1,
            ..ItemEdit::default()
        };
        set_item_edit(conn, ItemId(1), edit, 1).expect("set 1");
        set_item_edit(conn, ItemId(2), edit, 1).expect("set 2");
        conn.execute("DELETE FROM items WHERE id = 1", [])
            .expect("delete item");
        assert_eq!(get_item_edit(conn, ItemId(1)).expect("get"), None);
        assert_eq!(get_item_edit(conn, ItemId(2)).expect("get"), Some(edit));
    }

    #[test]
    fn an_edit_for_a_missing_item_is_rejected() {
        let db = db_with_items(&[1]);
        let edit = ItemEdit {
            turns: 1,
            ..ItemEdit::default()
        };
        assert!(set_item_edit(db.conn(), ItemId(99), edit, 1).is_err());
    }

    #[test]
    fn re_upserting_the_item_row_keeps_its_edit() {
        // The real write path (`upsert_items_batch`, used by the Eagle sync and imports) must
        // update the row in place, never REPLACE it: a REPLACE would fire the foreign-key
        // cascade and silently drop the edit.
        use crate::items::ItemRepository as _;
        use phoenix_core::{ContentRating, EagleId, Item, MediaKind};
        let mut db = db_with_items(&[1]);
        let edit = ItemEdit {
            turns: 2,
            flip_h: true,
            crop: Some(crop()),
        };
        set_item_edit(db.conn(), ItemId(1), edit, 1).expect("set");
        let renamed = Item {
            id: ItemId(1),
            eagle_id: EagleId("E1".to_string()),
            name: "renamed".to_string(),
            ext: "png".to_string(),
            kind: MediaKind::Image,
            size_bytes: 10,
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 0,
            modified_at_ms: 5,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: false,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: Vec::new(),
            tags: Vec::new(),
            palettes: Vec::new(),
            eagle_extra_json: None,
        };
        assert_eq!(db.upsert_items_batch(&[renamed]).expect("upsert"), 1);
        let name: String = db
            .conn()
            .query_row("SELECT name FROM items WHERE id = 1", [], |r| r.get(0))
            .expect("name");
        assert_eq!(name, "renamed", "the row really was rewritten");
        assert_eq!(
            get_item_edit(db.conn(), ItemId(1)).expect("get"),
            Some(edit)
        );
    }
}
