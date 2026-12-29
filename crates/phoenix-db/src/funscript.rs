//! Funscript associations (`funscript_links`, schema v11): which script a video plays with, when
//! the user chose one, plus the per-video sync offset and invert flag.
//!
//! Sparse and keyed by the video's item id; deleting the item removes its row. Scripts found by
//! name need no row. Never touches the library's own files.

use phoenix_core::{FolderId, ItemId, PhoenixError, Result};
use rusqlite::{Connection, OptionalExtension, params};

fn storage(context: &str, e: rusqlite::Error) -> PhoenixError {
    PhoenixError::Storage(format!("{context}: {e}"))
}

/// Most `offset_ms` magnitude kept (ten minutes is already absurd; this stops garbage).
pub const MAX_OFFSET_MS: i32 = 600_000;

/// Resolve a phone upload for this video only. Database values and the portable
/// library directory can both have come from another machine.
pub fn upload_path(data: &std::path::Path, id: ItemId, stored: &str) -> Option<std::path::PathBuf> {
    if stored != format!("{}.funscript", id.0) {
        return None;
    }
    let dir = data.join("funscripts");
    let file = dir.join(stored);
    for part in [data, &dir, &file] {
        crate::layout::require_plain(part).ok()?;
    }
    Some(file)
}

/// What a manual script choice points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// A funscript file on disk, anywhere (not copied).
    File(String),
    /// A funscript item of the library.
    Library(ItemId),
    /// A script a phone uploaded, kept in Suzaku's data folder under this file name.
    Upload(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunscriptLink {
    pub item_id: ItemId,
    /// The manual choice, or `None` when the row only carries settings.
    pub target: Option<LinkTarget>,
    /// Name shown for the chosen script.
    pub display_name: Option<String>,
    pub offset_ms: i32,
    pub inverted: bool,
    pub updated_at_ms: i64,
}

/// Raw column values of one `funscript_links` row.
struct RawLink {
    item_id: u32,
    kind: Option<String>,
    library_item_id: Option<u32>,
    file_path: Option<String>,
    stored_name: Option<String>,
    display_name: Option<String>,
    offset_ms: i64,
    inverted: i64,
    updated_at_ms: i64,
}

fn row_to_link(raw: RawLink) -> FunscriptLink {
    let target = match raw.kind.as_deref() {
        Some("file") => raw.file_path.map(LinkTarget::File),
        Some("library") => raw
            .library_item_id
            .map(|id| LinkTarget::Library(ItemId(id))),
        Some("upload") => raw.stored_name.map(LinkTarget::Upload),
        _ => None,
    };
    FunscriptLink {
        item_id: ItemId(raw.item_id),
        target,
        display_name: raw.display_name,
        offset_ms: raw
            .offset_ms
            .clamp(-i64::from(MAX_OFFSET_MS), i64::from(MAX_OFFSET_MS)) as i32,
        inverted: raw.inverted != 0,
        updated_at_ms: raw.updated_at_ms,
    }
}

/// The row of `video`, if any.
pub fn get_link(conn: &Connection, video: ItemId) -> Result<Option<FunscriptLink>> {
    conn.query_row(
        "SELECT item_id, kind, library_item_id, file_path, stored_name, display_name,
                offset_ms, inverted, updated_at_ms
         FROM funscript_links WHERE item_id = ?1",
        [video.0],
        |r| {
            Ok(row_to_link(RawLink {
                item_id: r.get(0)?,
                kind: r.get(1)?,
                library_item_id: r.get(2)?,
                file_path: r.get(3)?,
                stored_name: r.get(4)?,
                display_name: r.get(5)?,
                offset_ms: r.get(6)?,
                inverted: r.get(7)?,
                updated_at_ms: r.get(8)?,
            }))
        },
    )
    .optional()
    .map_err(|e| storage("read funscript link", e))
}

fn bind_target(target: &LinkTarget) -> (&'static str, Option<u32>, Option<&str>, Option<&str>) {
    match target {
        LinkTarget::File(path) => ("file", None, Some(path.as_str()), None),
        LinkTarget::Library(id) => ("library", Some(id.0), None, None),
        LinkTarget::Upload(name) => ("upload", None, None, Some(name.as_str())),
    }
}

/// Records the manual script choice for `video`, keeping its offset and invert settings.
pub fn set_target(
    conn: &Connection,
    video: ItemId,
    target: &LinkTarget,
    display_name: &str,
    now_ms: i64,
) -> Result<()> {
    let (kind, library, file, stored) = bind_target(target);
    conn.execute(
        "INSERT INTO funscript_links
            (item_id, kind, library_item_id, file_path, stored_name, display_name, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(item_id) DO UPDATE SET
            kind = excluded.kind,
            library_item_id = excluded.library_item_id,
            file_path = excluded.file_path,
            stored_name = excluded.stored_name,
            display_name = excluded.display_name,
            updated_at_ms = excluded.updated_at_ms",
        params![video.0, kind, library, file, stored, display_name, now_ms],
    )
    .map(|_| ())
    .map_err(|e| storage("save funscript link", e))
}

/// Saves the per-video sync offset (clamped) and invert flag, keeping the manual choice.
/// Default settings on a row with no manual choice remove the row.
pub fn set_settings(
    conn: &Connection,
    video: ItemId,
    offset_ms: i32,
    inverted: bool,
    now_ms: i64,
) -> Result<()> {
    let offset = offset_ms.clamp(-MAX_OFFSET_MS, MAX_OFFSET_MS);
    conn.execute(
        "INSERT INTO funscript_links (item_id, offset_ms, inverted, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(item_id) DO UPDATE SET
            offset_ms = excluded.offset_ms,
            inverted = excluded.inverted,
            updated_at_ms = excluded.updated_at_ms",
        params![video.0, offset, i64::from(inverted), now_ms],
    )
    .map_err(|e| storage("save funscript settings", e))?;
    prune_if_empty(conn, video)
}

/// Forgets the manual script choice (back to automatic matching), keeping offset and invert.
pub fn clear_target(conn: &Connection, video: ItemId) -> Result<()> {
    conn.execute(
        "UPDATE funscript_links SET kind = NULL, library_item_id = NULL, file_path = NULL,
                stored_name = NULL, display_name = NULL WHERE item_id = ?1",
        [video.0],
    )
    .map_err(|e| storage("clear funscript link", e))?;
    prune_if_empty(conn, video)
}

/// A row with no manual choice and default settings carries nothing: remove it.
fn prune_if_empty(conn: &Connection, video: ItemId) -> Result<()> {
    conn.execute(
        "DELETE FROM funscript_links
         WHERE item_id = ?1 AND kind IS NULL AND offset_ms = 0 AND inverted = 0",
        [video.0],
    )
    .map(|_| ())
    .map_err(|e| storage("prune funscript link", e))
}

/// One funscript item of the library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryScript {
    pub id: ItemId,
    /// Item name without extension, as stored (`clip` or `clip.roll`).
    pub name: String,
}

/// Funscript items sharing a library folder with `video`, newest first. Items in the trash are
/// ignored. Uses the folder membership index, so it stays cheap in a very large library.
pub fn funscripts_in_video_folders(conn: &Connection, video: ItemId) -> Result<Vec<LibraryScript>> {
    funscripts_in_video_folders_excluding_folders(conn, video, &[])
}

/// Companion to [`funscripts_in_video_folders`] that omits any funscript residing in a locked
/// folder listed in `excluded_folders`.
pub fn funscripts_in_video_folders_excluding_folders(
    conn: &Connection,
    video: ItemId,
    excluded_folders: &[FolderId],
) -> Result<Vec<LibraryScript>> {
    if excluded_folders.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "SELECT DISTINCT s.id, s.name
                 FROM item_folders v
                 JOIN item_folders f ON f.folder_id = v.folder_id
                 JOIN items s ON s.id = f.item_id
                 WHERE v.item_id = ?1 AND s.ext = 'funscript' AND s.trashed_at_ms IS NULL
                 ORDER BY s.id DESC
                 LIMIT 200",
            )
            .map_err(|e| storage("prepare folder funscripts", e))?;
        let rows = stmt
            .query_map([video.0], |r| {
                Ok(LibraryScript {
                    id: ItemId(r.get(0)?),
                    name: r.get(1)?,
                })
            })
            .map_err(|e| storage("query folder funscripts", e))?;
        return rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| storage("read folder funscripts", e));
    }
    let locked_json = encode_folder_ids_json(excluded_folders)?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT s.id, s.name
             FROM item_folders v
             JOIN item_folders f ON f.folder_id = v.folder_id
             JOIN items s ON s.id = f.item_id
             WHERE v.item_id = ?1 AND s.ext = 'funscript' AND s.trashed_at_ms IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM item_folders lf
                   WHERE lf.item_id = s.id
                     AND lf.folder_id IN (SELECT value FROM json_each(?2))
               )
             ORDER BY s.id DESC
             LIMIT 200",
        )
        .map_err(|e| storage("prepare lock-aware folder funscripts", e))?;
    let rows = stmt
        .query_map(params![video.0, locked_json], |r| {
            Ok(LibraryScript {
                id: ItemId(r.get(0)?),
                name: r.get(1)?,
            })
        })
        .map_err(|e| storage("query lock-aware folder funscripts", e))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| storage("read lock-aware folder funscripts", e))
}

/// Funscript items whose name contains `needle` (empty: any), for the manual picker.
pub fn search_library_funscripts(
    conn: &Connection,
    needle: &str,
    limit: usize,
) -> Result<Vec<LibraryScript>> {
    search_library_funscripts_excluding_folders(conn, needle, limit, &[])
}

/// Companion to [`search_library_funscripts`] that excludes funscript items belonging to any
/// locked folder listed in `excluded_folders`.
pub fn search_library_funscripts_excluding_folders(
    conn: &Connection,
    needle: &str,
    limit: usize,
    excluded_folders: &[FolderId],
) -> Result<Vec<LibraryScript>> {
    let pattern = crate::search::like_pattern(needle);
    let capped = limit.clamp(1, 500) as i64;
    if excluded_folders.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, name FROM items
                 WHERE ext = 'funscript' AND trashed_at_ms IS NULL AND name LIKE ?1 ESCAPE '\\'
                 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(|e| storage("prepare funscript search", e))?;
        let rows = stmt
            .query_map(params![pattern, capped], |r| {
                Ok(LibraryScript {
                    id: ItemId(r.get(0)?),
                    name: r.get(1)?,
                })
            })
            .map_err(|e| storage("query funscript search", e))?;
        return rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| storage("read funscript search", e));
    }
    let locked_json = encode_folder_ids_json(excluded_folders)?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT i.id, i.name FROM items i
             WHERE i.ext = 'funscript' AND i.trashed_at_ms IS NULL AND i.name LIKE ?1 ESCAPE '\\'
               AND NOT EXISTS (
                   SELECT 1 FROM item_folders lf
                   WHERE lf.item_id = i.id
                     AND lf.folder_id IN (SELECT value FROM json_each(?3))
               )
             ORDER BY i.id DESC LIMIT ?2",
        )
        .map_err(|e| storage("prepare lock-aware funscript search", e))?;
    let rows = stmt
        .query_map(params![pattern, capped, locked_json], |r| {
            Ok(LibraryScript {
                id: ItemId(r.get(0)?),
                name: r.get(1)?,
            })
        })
        .map_err(|e| storage("query lock-aware funscript search", e))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| storage("read lock-aware funscript search", e))
}

fn encode_folder_ids_json(folders: &[FolderId]) -> Result<String> {
    let mut unique: Vec<u32> = folders.iter().map(|f| f.0).collect();
    unique.sort_unstable();
    unique.dedup();
    serde_json::to_string(&unique)
        .map_err(|e| PhoenixError::Storage(format!("encode excluded folder ids: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;
    use crate::schema::{
        MIGRATION_0001_INIT, SCHEMA_VERSION, configure_connection, run_migrations,
    };

    fn db() -> PhoenixDb {
        let db = PhoenixDb::open_in_memory().expect("db");
        for (id, name, ext) in [
            (1u32, "clip", "mp4"),
            (2, "clip", "funscript"),
            (3, "clip.roll", "funscript"),
            (4, "elsewhere", "funscript"),
            (5, "trashed", "funscript"),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                     VALUES (?1, ?2, ?3, ?4, 'other', 0, 0, '')",
                    params![id, format!("E{id}"), name, ext],
                )
                .expect("insert item");
        }
        db.conn()
            .execute("UPDATE items SET trashed_at_ms = 5 WHERE id = 5", [])
            .unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO folders (id, name) VALUES (10, 'A'), (11, 'B');
                 INSERT INTO item_folders (item_id, folder_id) VALUES (1,10),(2,10),(3,10),(4,11),(5,10);",
            )
            .expect("folders");
        db
    }

    #[test]
    fn fresh_database_has_the_table() {
        let db = db();
        let version: u32 = db
            .conn()
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(get_link(db.conn(), ItemId(1)).unwrap(), None);
    }

    #[test]
    fn upgrading_a_v10_database_adds_only_the_links_table() {
        let mut conn = Connection::open_in_memory().unwrap();
        configure_connection(&conn).unwrap();
        run_migrations(&mut conn).unwrap();
        conn.execute_batch("DROP TABLE funscript_links; PRAGMA user_version = 10;")
            .unwrap();
        run_migrations(&mut conn).unwrap();
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        conn.query_row("SELECT COUNT(*) FROM funscript_links", [], |r| {
            r.get::<_, i64>(0)
        })
        .expect("table exists");
        let _ = MIGRATION_0001_INIT;
    }

    #[test]
    fn manual_target_round_trips_for_every_kind() {
        let db = db();
        let c = db.conn();
        for target in [
            LinkTarget::File("D:\\scripts\\a.funscript".into()),
            LinkTarget::Library(ItemId(2)),
            LinkTarget::Upload("1.funscript".into()),
        ] {
            set_target(c, ItemId(1), &target, "name", 9).unwrap();
            let link = get_link(c, ItemId(1)).unwrap().unwrap();
            assert_eq!(link.target, Some(target));
            assert_eq!(link.display_name.as_deref(), Some("name"));
            assert_eq!(link.updated_at_ms, 9);
        }
    }

    #[test]
    fn settings_survive_choosing_and_clearing_a_script() {
        let db = db();
        let c = db.conn();
        set_settings(c, ItemId(1), 250, true, 1).unwrap();
        set_target(c, ItemId(1), &LinkTarget::Library(ItemId(2)), "clip", 2).unwrap();
        let link = get_link(c, ItemId(1)).unwrap().unwrap();
        assert_eq!((link.offset_ms, link.inverted), (250, true));
        clear_target(c, ItemId(1)).unwrap();
        let link = get_link(c, ItemId(1)).unwrap().unwrap();
        assert_eq!(link.target, None);
        assert_eq!(
            (link.offset_ms, link.inverted),
            (250, true),
            "tuning is kept"
        );
    }

    #[test]
    fn a_row_with_nothing_to_say_is_removed() {
        let db = db();
        let c = db.conn();
        set_settings(c, ItemId(1), 100, false, 1).unwrap();
        assert!(get_link(c, ItemId(1)).unwrap().is_some());
        set_settings(c, ItemId(1), 0, false, 2).unwrap();
        assert_eq!(get_link(c, ItemId(1)).unwrap(), None);
        set_target(c, ItemId(1), &LinkTarget::Library(ItemId(2)), "x", 3).unwrap();
        clear_target(c, ItemId(1)).unwrap();
        assert_eq!(get_link(c, ItemId(1)).unwrap(), None);
    }

    #[test]
    fn offset_is_clamped() {
        let db = db();
        set_settings(db.conn(), ItemId(1), i32::MAX, false, 1).unwrap();
        assert_eq!(
            get_link(db.conn(), ItemId(1)).unwrap().unwrap().offset_ms,
            MAX_OFFSET_MS
        );
    }

    #[test]
    fn deleting_the_video_or_the_chosen_script_item_is_handled() {
        let db = db();
        let c = db.conn();
        set_target(c, ItemId(1), &LinkTarget::Library(ItemId(2)), "clip", 1).unwrap();
        set_settings(c, ItemId(1), 50, false, 1).unwrap();
        c.execute("DELETE FROM items WHERE id = 2", []).unwrap();
        let link = get_link(c, ItemId(1)).unwrap().unwrap();
        assert_eq!(
            link.target, None,
            "a vanished script item falls back to automatic matching"
        );
        assert_eq!(link.offset_ms, 50);
        c.execute("DELETE FROM items WHERE id = 1", []).unwrap();
        assert_eq!(
            get_link(c, ItemId(1)).unwrap(),
            None,
            "the row goes with its video"
        );
    }

    #[test]
    fn folder_lookup_finds_same_folder_funscripts_only() {
        let db = db();
        let found = funscripts_in_video_folders(db.conn(), ItemId(1)).unwrap();
        let names: Vec<(u32, &str)> = found.iter().map(|s| (s.id.0, s.name.as_str())).collect();
        assert_eq!(
            names,
            [(3, "clip.roll"), (2, "clip")],
            "other folders and the trash are skipped"
        );
    }

    #[test]
    fn picker_search_escapes_wildcards() {
        let db = db();
        assert_eq!(
            search_library_funscripts(db.conn(), "clip", 10)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            search_library_funscripts(db.conn(), "", 10).unwrap().len(),
            3
        );
        assert!(
            search_library_funscripts(db.conn(), "%", 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn lock_aware_funscript_queries_exclude_locked_folders() {
        let db = db();
        // Exclude folder 11: item 4 ("elsewhere") is hidden, items 2 & 3 in folder 10 remain.
        let filtered =
            search_library_funscripts_excluding_folders(db.conn(), "", 10, &[FolderId(11)])
                .unwrap();
        let ids: Vec<u32> = filtered.iter().map(|s| s.id.0).collect();
        assert_eq!(ids, vec![3, 2]);

        // Exclude folder 10: items 2 & 3 are hidden, only item 4 remains in search and none in folder 10.
        let only_b =
            search_library_funscripts_excluding_folders(db.conn(), "", 10, &[FolderId(10)])
                .unwrap();
        assert_eq!(only_b.iter().map(|s| s.id.0).collect::<Vec<_>>(), vec![4]);
        assert!(
            funscripts_in_video_folders_excluding_folders(db.conn(), ItemId(1), &[FolderId(10)])
                .unwrap()
                .is_empty()
        );
    }
}
