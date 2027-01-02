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

/// Validates a 64-character lowercase hex BLAKE3 pool hash.
pub fn is_valid_pool_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Resolve a raw pool script under `<data_dir>/funscripts/pool/<hash>.funscript` safely.
pub fn pool_path(data: &std::path::Path, hash: &str) -> Option<std::path::PathBuf> {
    if !is_valid_pool_hash(hash) {
        return None;
    }
    let funscripts_dir = data.join("funscripts");
    let pool_dir = funscripts_dir.join("pool");
    let file = pool_dir.join(format!("{hash}.funscript"));
    for part in [data, &funscripts_dir, &pool_dir, &file] {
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
    /// A script stored in the invisible funscript pool (`<data_dir>/funscripts/pool/<hash>.funscript`).
    Pool(String),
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
        Some("pool") => raw
            .stored_name
            .filter(|h| is_valid_pool_hash(h))
            .map(LinkTarget::Pool),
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
        LinkTarget::Pool(hash) => ("pool", None, None, Some(hash.as_str())),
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

// ---------------------------------------------------------------------------
// Invisible Funscript Pool, Video Signatures & Review Queue (schema v27)
// ---------------------------------------------------------------------------

/// One row of `funscript_pool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolScriptRow {
    pub hash: String,
    pub original_name: String,
    pub axis: String,
    pub group_key: String,
    pub creator_norm: String,
    pub series_norm: String,
    pub title_norm: String,
    pub date_ymd: Option<String>,
    pub variant_flags: String,
    pub duration_ms: u64,
    pub metadata_duration_ms: Option<u64>,
    pub action_count: u64,
    pub chapters_json: String,
    pub pauses_json: String,
    pub speed_env: Vec<u8>,
    pub matched_item_id: Option<ItemId>,
    pub match_kind: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Compact pool item for pickers and daemon `/api/funscript/pool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSummary {
    pub hash: String,
    pub original_name: String,
    pub axis: String,
    pub duration_ms: u64,
    pub matched_item_id: Option<ItemId>,
    pub match_kind: Option<String>,
}

/// Aggregate pool + review counts for the RunnerPanel summary line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub total_scripts: usize,
    pub matched_scripts: usize,
    pub stitched_scripts: usize,
    pub review_count: usize,
}

/// Cached audiovisual signature row in `funscript_video_sigs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSigRow {
    pub item_id: ItemId,
    pub file_size: u64,
    pub file_mtime_ns: i64,
    pub duration_ms: u64,
    pub dhash_2fps: Vec<u8>,
    pub cuts_10fps: Vec<u8>,
    pub motion_10fps: Vec<u8>,
    pub audio_20hz: Vec<u8>,
    pub updated_at_ms: i64,
}

/// Pending moderate-confidence proposal in `funscript_review_queue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewProposal {
    pub id: i64,
    pub pool_hash: String,
    pub pool_name: String,
    pub video_item_id: ItemId,
    pub video_name: String,
    pub proposal_kind: String,
    pub video_start_ms: u64,
    pub video_end_ms: u64,
    pub script_in_ms: u64,
    pub script_out_ms: u64,
    pub rate_ppm: i64,
    pub score_bps: i64,
    pub margin_bps: i64,
    pub created_at_ms: i64,
}

fn read_pool_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PoolScriptRow> {
    let matched: Option<u32> = r.get(15)?;
    let meta_dur: Option<i64> = r.get(10)?;
    Ok(PoolScriptRow {
        hash: r.get(0)?,
        original_name: r.get(1)?,
        axis: r.get(2)?,
        group_key: r.get(3)?,
        creator_norm: r.get(4)?,
        series_norm: r.get(5)?,
        title_norm: r.get(6)?,
        date_ymd: r.get(7)?,
        variant_flags: r.get(8)?,
        duration_ms: r.get::<_, i64>(9)?.max(0) as u64,
        metadata_duration_ms: meta_dur.filter(|&d| d > 0).map(|d| d as u64),
        action_count: r.get::<_, i64>(11)?.max(0) as u64,
        chapters_json: r.get(12)?,
        pauses_json: r.get(13)?,
        speed_env: r.get(14)?,
        matched_item_id: matched.map(ItemId),
        match_kind: r.get(16)?,
        created_at_ms: r.get(17)?,
        updated_at_ms: r.get(18)?,
    })
}

/// Inserts or updates a script entry in `funscript_pool`, preserving any existing match link
/// when re-ingesting the same content hash.
pub fn upsert_pool_script(conn: &Connection, row: &PoolScriptRow) -> Result<()> {
    conn.execute(
        "INSERT INTO funscript_pool (
            hash, original_name, axis, group_key, creator_norm, series_norm, title_norm,
            date_ymd, variant_flags, duration_ms, metadata_duration_ms, action_count,
            chapters_json, pauses_json, speed_env, matched_item_id, match_kind,
            created_at_ms, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19
         )
         ON CONFLICT(hash) DO UPDATE SET
            original_name = CASE
                WHEN length(excluded.original_name) > length(funscript_pool.original_name)
                THEN excluded.original_name ELSE funscript_pool.original_name END,
            group_key = CASE
                WHEN funscript_pool.group_key = '' THEN excluded.group_key
                ELSE funscript_pool.group_key END,
            updated_at_ms = excluded.updated_at_ms",
        params![
            row.hash,
            row.original_name,
            row.axis,
            row.group_key,
            row.creator_norm,
            row.series_norm,
            row.title_norm,
            row.date_ymd,
            row.variant_flags,
            row.duration_ms as i64,
            row.metadata_duration_ms.map(|d| d as i64),
            row.action_count as i64,
            row.chapters_json,
            row.pauses_json,
            row.speed_env,
            row.matched_item_id.map(|id| id.0),
            row.match_kind,
            row.created_at_ms,
            row.updated_at_ms,
        ],
    )
    .map(|_| ())
    .map_err(|e| storage("upsert funscript pool script", e))
}

pub fn get_pool_script(conn: &Connection, hash: &str) -> Result<Option<PoolScriptRow>> {
    conn.query_row(
        "SELECT hash, original_name, axis, group_key, creator_norm, series_norm, title_norm,
                date_ymd, variant_flags, duration_ms, metadata_duration_ms, action_count,
                chapters_json, pauses_json, speed_env, matched_item_id, match_kind,
                created_at_ms, updated_at_ms
         FROM funscript_pool WHERE hash = ?1",
        [hash],
        read_pool_row,
    )
    .optional()
    .map_err(|e| storage("read funscript pool script", e))
}

pub fn list_pool_scripts(
    conn: &Connection,
    axis: Option<&str>,
    unmatched_only: bool,
) -> Result<Vec<PoolScriptRow>> {
    let sql = match (axis.is_some(), unmatched_only) {
        (true, true) => {
            "SELECT hash, original_name, axis, group_key, creator_norm, series_norm, title_norm,
                    date_ymd, variant_flags, duration_ms, metadata_duration_ms, action_count,
                    chapters_json, pauses_json, speed_env, matched_item_id, match_kind,
                    created_at_ms, updated_at_ms
             FROM funscript_pool WHERE axis = ?1 AND matched_item_id IS NULL
             ORDER BY created_at_ms DESC"
        }
        (true, false) => {
            "SELECT hash, original_name, axis, group_key, creator_norm, series_norm, title_norm,
                    date_ymd, variant_flags, duration_ms, metadata_duration_ms, action_count,
                    chapters_json, pauses_json, speed_env, matched_item_id, match_kind,
                    created_at_ms, updated_at_ms
             FROM funscript_pool WHERE axis = ?1
             ORDER BY created_at_ms DESC"
        }
        (false, true) => {
            "SELECT hash, original_name, axis, group_key, creator_norm, series_norm, title_norm,
                    date_ymd, variant_flags, duration_ms, metadata_duration_ms, action_count,
                    chapters_json, pauses_json, speed_env, matched_item_id, match_kind,
                    created_at_ms, updated_at_ms
             FROM funscript_pool WHERE matched_item_id IS NULL
             ORDER BY created_at_ms DESC"
        }
        (false, false) => {
            "SELECT hash, original_name, axis, group_key, creator_norm, series_norm, title_norm,
                    date_ymd, variant_flags, duration_ms, metadata_duration_ms, action_count,
                    chapters_json, pauses_json, speed_env, matched_item_id, match_kind,
                    created_at_ms, updated_at_ms
             FROM funscript_pool
             ORDER BY created_at_ms DESC"
        }
    };
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|e| storage("prepare list funscript pool", e))?;
    let rows = if let Some(axis) = axis {
        stmt.query_map([axis], read_pool_row)
    } else {
        stmt.query_map([], read_pool_row)
    }
    .map_err(|e| storage("query list funscript pool", e))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| storage("read list funscript pool", e))
}

pub fn list_pool_siblings_by_group(
    conn: &Connection,
    group_key: &str,
) -> Result<Vec<PoolScriptRow>> {
    if group_key.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT hash, original_name, axis, group_key, creator_norm, series_norm, title_norm,
                    date_ymd, variant_flags, duration_ms, metadata_duration_ms, action_count,
                    chapters_json, pauses_json, speed_env, matched_item_id, match_kind,
                    created_at_ms, updated_at_ms
             FROM funscript_pool WHERE group_key = ?1 AND axis != 'main'
             ORDER BY axis ASC",
        )
        .map_err(|e| storage("prepare pool siblings", e))?;
    let rows = stmt
        .query_map([group_key], read_pool_row)
        .map_err(|e| storage("query pool siblings", e))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| storage("read pool siblings", e))
}

pub fn set_pool_match(
    conn: &Connection,
    hash: &str,
    matched_item_id: Option<ItemId>,
    match_kind: Option<&str>,
    now_ms: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE funscript_pool
         SET matched_item_id = ?2, match_kind = ?3, updated_at_ms = ?4
         WHERE hash = ?1",
        params![hash, matched_item_id.map(|id| id.0), match_kind, now_ms],
    )
    .map(|_| ())
    .map_err(|e| storage("update pool match", e))
}

/// Lock-aware search of main-axis scripts in `funscript_pool`: omits any script whose matched
/// item belongs to a locked folder in `excluded_folders`.
pub fn search_pool_funscripts_excluding_folders(
    conn: &Connection,
    needle: &str,
    limit: usize,
    excluded_folders: &[FolderId],
) -> Result<Vec<PoolSummary>> {
    let pattern = crate::search::like_pattern(needle);
    let capped = limit.clamp(1, 500) as i64;
    if excluded_folders.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "SELECT hash, original_name, axis, duration_ms, matched_item_id, match_kind
                 FROM funscript_pool
                 WHERE axis = 'main' AND original_name LIKE ?1 ESCAPE '\\'
                 ORDER BY updated_at_ms DESC, original_name ASC
                 LIMIT ?2",
            )
            .map_err(|e| storage("prepare pool search", e))?;
        let rows = stmt
            .query_map(params![pattern, capped], |r| {
                let matched: Option<u32> = r.get(4)?;
                Ok(PoolSummary {
                    hash: r.get(0)?,
                    original_name: r.get(1)?,
                    axis: r.get(2)?,
                    duration_ms: r.get::<_, i64>(3)?.max(0) as u64,
                    matched_item_id: matched.map(ItemId),
                    match_kind: r.get(5)?,
                })
            })
            .map_err(|e| storage("query pool search", e))?;
        return rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| storage("read pool search", e));
    }
    let locked_json = encode_folder_ids_json(excluded_folders)?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT p.hash, p.original_name, p.axis, p.duration_ms, p.matched_item_id, p.match_kind
             FROM funscript_pool p
             WHERE p.axis = 'main' AND p.original_name LIKE ?1 ESCAPE '\\'
               AND (
                   p.matched_item_id IS NULL
                   OR NOT EXISTS (
                       SELECT 1 FROM item_folders lf
                       WHERE lf.item_id = p.matched_item_id
                         AND lf.folder_id IN (SELECT value FROM json_each(?3))
                   )
               )
             ORDER BY p.updated_at_ms DESC, p.original_name ASC
             LIMIT ?2",
        )
        .map_err(|e| storage("prepare lock-aware pool search", e))?;
    let rows = stmt
        .query_map(params![pattern, capped, locked_json], |r| {
            let matched: Option<u32> = r.get(4)?;
            Ok(PoolSummary {
                hash: r.get(0)?,
                original_name: r.get(1)?,
                axis: r.get(2)?,
                duration_ms: r.get::<_, i64>(3)?.max(0) as u64,
                matched_item_id: matched.map(ItemId),
                match_kind: r.get(5)?,
            })
        })
        .map_err(|e| storage("query lock-aware pool search", e))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| storage("read lock-aware pool search", e))
}

/// Checks whether a pool script is accessible (not matched to an item in `excluded_folders`).
pub fn is_pool_script_unlocked(
    conn: &Connection,
    hash: &str,
    excluded_folders: &[FolderId],
) -> Result<bool> {
    if excluded_folders.is_empty() {
        return Ok(true);
    }
    let locked_json = encode_folder_ids_json(excluded_folders)?;
    let locked: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM funscript_pool p
                JOIN item_folders lf ON lf.item_id = p.matched_item_id
                WHERE p.hash = ?1
                  AND lf.folder_id IN (SELECT value FROM json_each(?2))
            )",
            params![hash, locked_json],
            |r| r.get(0),
        )
        .map_err(|e| storage("check pool script lock", e))?;
    Ok(!locked)
}

pub fn pool_stats_excluding_folders(
    conn: &Connection,
    excluded_folders: &[FolderId],
) -> Result<PoolStats> {
    if excluded_folders.is_empty() {
        let (total, matched, stitched): (i64, i64, i64) = conn
            .query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN matched_item_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN match_kind = 'stitched' THEN 1 ELSE 0 END), 0)
                 FROM funscript_pool WHERE axis = 'main'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| storage("query pool stats", e))?;
        let review: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM funscript_review_queue q
                 JOIN items i ON i.id = q.video_item_id
                 WHERE i.trashed_at_ms IS NULL",
                [],
                |r| r.get(0),
            )
            .map_err(|e| storage("query review count", e))?;
        return Ok(PoolStats {
            total_scripts: total.max(0) as usize,
            matched_scripts: matched.max(0) as usize,
            stitched_scripts: stitched.max(0) as usize,
            review_count: review.max(0) as usize,
        });
    }
    let locked_json = encode_folder_ids_json(excluded_folders)?;
    let (total, matched, stitched): (i64, i64, i64) = conn
        .query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN p.matched_item_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN p.match_kind = 'stitched' THEN 1 ELSE 0 END), 0)
             FROM funscript_pool p
             WHERE p.axis = 'main'
               AND (
                   p.matched_item_id IS NULL
                   OR NOT EXISTS (
                       SELECT 1 FROM item_folders lf
                       WHERE lf.item_id = p.matched_item_id
                         AND lf.folder_id IN (SELECT value FROM json_each(?1))
                   )
               )",
            [&locked_json],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| storage("query lock-aware pool stats", e))?;
    let review: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM funscript_review_queue q
             JOIN items i ON i.id = q.video_item_id
             WHERE i.trashed_at_ms IS NULL
               AND NOT EXISTS (
                 SELECT 1 FROM item_folders lf
                 WHERE lf.item_id = q.video_item_id
                   AND lf.folder_id IN (SELECT value FROM json_each(?1))
             )",
            [&locked_json],
            |r| r.get(0),
        )
        .map_err(|e| storage("query lock-aware review count", e))?;
    Ok(PoolStats {
        total_scripts: total.max(0) as usize,
        matched_scripts: matched.max(0) as usize,
        stitched_scripts: stitched.max(0) as usize,
        review_count: review.max(0) as usize,
    })
}

pub fn get_video_sig(conn: &Connection, item_id: ItemId) -> Result<Option<VideoSigRow>> {
    conn.query_row(
        "SELECT item_id, file_size, file_mtime_ns, duration_ms,
                dhash_2fps, cuts_10fps, motion_10fps, audio_20hz, updated_at_ms
         FROM funscript_video_sigs WHERE item_id = ?1",
        [item_id.0],
        |r| {
            Ok(VideoSigRow {
                item_id: ItemId(r.get(0)?),
                file_size: r.get::<_, i64>(1)?.max(0) as u64,
                file_mtime_ns: r.get(2)?,
                duration_ms: r.get::<_, i64>(3)?.max(0) as u64,
                dhash_2fps: r.get(4)?,
                cuts_10fps: r.get(5)?,
                motion_10fps: r.get(6)?,
                audio_20hz: r.get(7)?,
                updated_at_ms: r.get(8)?,
            })
        },
    )
    .optional()
    .map_err(|e| storage("read video sig", e))
}

pub fn upsert_video_sig(conn: &Connection, sig: &VideoSigRow) -> Result<()> {
    conn.execute(
        "INSERT INTO funscript_video_sigs (
            item_id, file_size, file_mtime_ns, duration_ms,
            dhash_2fps, cuts_10fps, motion_10fps, audio_20hz, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(item_id) DO UPDATE SET
            file_size = excluded.file_size,
            file_mtime_ns = excluded.file_mtime_ns,
            duration_ms = excluded.duration_ms,
            dhash_2fps = excluded.dhash_2fps,
            cuts_10fps = excluded.cuts_10fps,
            motion_10fps = excluded.motion_10fps,
            audio_20hz = excluded.audio_20hz,
            updated_at_ms = excluded.updated_at_ms",
        params![
            sig.item_id.0,
            sig.file_size as i64,
            sig.file_mtime_ns,
            sig.duration_ms as i64,
            sig.dhash_2fps,
            sig.cuts_10fps,
            sig.motion_10fps,
            sig.audio_20hz,
            sig.updated_at_ms,
        ],
    )
    .map(|_| ())
    .map_err(|e| storage("upsert video sig", e))
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_review_proposal(
    conn: &Connection,
    pool_hash: &str,
    video_item_id: ItemId,
    proposal_kind: &str,
    video_start_ms: u64,
    video_end_ms: u64,
    script_in_ms: u64,
    script_out_ms: u64,
    rate_ppm: i64,
    score_bps: i64,
    margin_bps: i64,
    now_ms: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO funscript_review_queue (
            pool_hash, video_item_id, proposal_kind,
            video_start_ms, video_end_ms, script_in_ms, script_out_ms,
            rate_ppm, score_bps, margin_bps, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(pool_hash, video_item_id, video_start_ms) DO UPDATE SET
            proposal_kind = excluded.proposal_kind,
            video_end_ms = excluded.video_end_ms,
            script_in_ms = excluded.script_in_ms,
            script_out_ms = excluded.script_out_ms,
            rate_ppm = excluded.rate_ppm,
            score_bps = excluded.score_bps,
            margin_bps = excluded.margin_bps",
        params![
            pool_hash,
            video_item_id.0,
            proposal_kind,
            video_start_ms as i64,
            video_end_ms as i64,
            script_in_ms as i64,
            script_out_ms as i64,
            rate_ppm,
            score_bps,
            margin_bps,
            now_ms,
        ],
    )
    .map(|_| ())
    .map_err(|e| storage("upsert review proposal", e))
}

pub fn list_review_proposals_excluding_folders(
    conn: &Connection,
    limit: usize,
    excluded_folders: &[FolderId],
) -> Result<Vec<ReviewProposal>> {
    let capped = limit.clamp(1, 200) as i64;
    if excluded_folders.is_empty() {
        let mut stmt = conn
            .prepare_cached(
                "SELECT q.id, q.pool_hash, p.original_name, q.video_item_id, i.name,
                        q.proposal_kind, q.video_start_ms, q.video_end_ms,
                        q.script_in_ms, q.script_out_ms, q.rate_ppm,
                        q.score_bps, q.margin_bps, q.created_at_ms
                 FROM funscript_review_queue q
                 JOIN funscript_pool p ON p.hash = q.pool_hash
                 JOIN items i ON i.id = q.video_item_id
                 WHERE i.trashed_at_ms IS NULL
                 ORDER BY q.score_bps DESC, q.id DESC
                 LIMIT ?1",
            )
            .map_err(|e| storage("prepare list review queue", e))?;
        let rows = stmt
            .query_map([capped], read_review_row)
            .map_err(|e| storage("query list review queue", e))?;
        return rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| storage("read list review queue", e));
    }
    let locked_json = encode_folder_ids_json(excluded_folders)?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT q.id, q.pool_hash, p.original_name, q.video_item_id, i.name,
                    q.proposal_kind, q.video_start_ms, q.video_end_ms,
                    q.script_in_ms, q.script_out_ms, q.rate_ppm,
                    q.score_bps, q.margin_bps, q.created_at_ms
             FROM funscript_review_queue q
             JOIN funscript_pool p ON p.hash = q.pool_hash
             JOIN items i ON i.id = q.video_item_id
             WHERE i.trashed_at_ms IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM item_folders lf
                   WHERE lf.item_id = q.video_item_id
                     AND lf.folder_id IN (SELECT value FROM json_each(?2))
               )
             ORDER BY q.score_bps DESC, q.id DESC
             LIMIT ?1",
        )
        .map_err(|e| storage("prepare lock-aware review queue", e))?;
    let rows = stmt
        .query_map(params![capped, locked_json], read_review_row)
        .map_err(|e| storage("query lock-aware review queue", e))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| storage("read lock-aware review queue", e))
}

fn read_review_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ReviewProposal> {
    Ok(ReviewProposal {
        id: r.get(0)?,
        pool_hash: r.get(1)?,
        pool_name: r.get(2)?,
        video_item_id: ItemId(r.get(3)?),
        video_name: r.get(4)?,
        proposal_kind: r.get(5)?,
        video_start_ms: r.get::<_, i64>(6)?.max(0) as u64,
        video_end_ms: r.get::<_, i64>(7)?.max(0) as u64,
        script_in_ms: r.get::<_, i64>(8)?.max(0) as u64,
        script_out_ms: r.get::<_, i64>(9)?.max(0) as u64,
        rate_ppm: r.get(10)?,
        score_bps: r.get(11)?,
        margin_bps: r.get(12)?,
        created_at_ms: r.get(13)?,
    })
}

pub fn get_review_proposal(conn: &Connection, id: i64) -> Result<Option<ReviewProposal>> {
    conn.query_row(
        "SELECT q.id, q.pool_hash, p.original_name, q.video_item_id, i.name,
                q.proposal_kind, q.video_start_ms, q.video_end_ms,
                q.script_in_ms, q.script_out_ms, q.rate_ppm,
                q.score_bps, q.margin_bps, q.created_at_ms
         FROM funscript_review_queue q
         JOIN funscript_pool p ON p.hash = q.pool_hash
         JOIN items i ON i.id = q.video_item_id
         WHERE q.id = ?1",
        [id],
        read_review_row,
    )
    .optional()
    .map_err(|e| storage("read review proposal", e))
}

pub fn delete_review_proposal(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM funscript_review_queue WHERE id = ?1", [id])
        .map(|_| ())
        .map_err(|e| storage("delete review proposal", e))
}

pub fn delete_review_proposals_for_pool(conn: &Connection, pool_hash: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM funscript_review_queue WHERE pool_hash = ?1",
        [pool_hash],
    )
    .map(|_| ())
    .map_err(|e| storage("delete review proposals for pool", e))
}

/// Migrates any `funscript_links` row pointing at a legacy `ext = 'funscript'` library item
/// (`kind = 'library'`, `library_item_id = old_item_id`) over to `LinkTarget::Pool(pool_hash)`.
pub fn migrate_library_links_to_pool(
    conn: &Connection,
    old_item_id: ItemId,
    pool_hash: &str,
    display_name: &str,
    now_ms: i64,
) -> Result<usize> {
    conn.execute(
        "UPDATE funscript_links
         SET kind = 'pool',
             library_item_id = NULL,
             file_path = NULL,
             stored_name = ?2,
             display_name = COALESCE(display_name, ?3),
             updated_at_ms = ?4
         WHERE kind = 'library' AND library_item_id = ?1",
        params![old_item_id.0, pool_hash, display_name, now_ms],
    )
    .map_err(|e| storage("migrate funscript library link to pool", e))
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
        let sample_hash = "a".repeat(64);
        for target in [
            LinkTarget::File("D:\\scripts\\a.funscript".into()),
            LinkTarget::Library(ItemId(2)),
            LinkTarget::Upload("1.funscript".into()),
            LinkTarget::Pool(sample_hash),
        ] {
            set_target(c, ItemId(1), &target, "name", 9).unwrap();
            let link = get_link(c, ItemId(1)).unwrap().unwrap();
            assert_eq!(link.target, Some(target));
            assert_eq!(link.display_name.as_deref(), Some("name"));
            assert_eq!(link.updated_at_ms, 9);
        }
    }

    #[test]
    fn pool_video_sigs_review_queue_and_legacy_link_migration_work() {
        let db = db();
        let c = db.conn();
        let hash = "0123456789abcdef".repeat(4);
        let row = PoolScriptRow {
            hash: hash.clone(),
            original_name: "[Totonito] Alya".into(),
            axis: "main".into(),
            group_key: "grp1".into(),
            creator_norm: "totonito".into(),
            series_norm: String::new(),
            title_norm: "alya".into(),
            date_ymd: Some("2025-04-02".into()),
            variant_flags: "en".into(),
            duration_ms: 95_000,
            metadata_duration_ms: Some(96_000),
            action_count: 400,
            chapters_json: "[]".into(),
            pauses_json: "[]".into(),
            speed_env: vec![10, 20, 30],
            matched_item_id: None,
            match_kind: None,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        upsert_pool_script(c, &row).unwrap();
        assert_eq!(
            get_pool_script(c, &hash).unwrap().unwrap().original_name,
            "[Totonito] Alya"
        );

        // Lock-aware pool search hides scripts matched to items in a locked folder.
        set_pool_match(c, &hash, Some(ItemId(1)), Some("exact"), 200).unwrap();
        assert_eq!(
            search_pool_funscripts_excluding_folders(c, "", 20, &[])
                .unwrap()
                .len(),
            1
        );
        assert!(
            search_pool_funscripts_excluding_folders(c, "", 20, &[FolderId(10)])
                .unwrap()
                .is_empty()
        );
        assert!(!is_pool_script_unlocked(c, &hash, &[FolderId(10)]).unwrap());
        assert!(is_pool_script_unlocked(c, &hash, &[FolderId(11)]).unwrap());

        // Video sig round-trip.
        let sig = VideoSigRow {
            item_id: ItemId(1),
            file_size: 1024,
            file_mtime_ns: 999,
            duration_ms: 96_000,
            dhash_2fps: vec![1, 2, 3, 4, 5, 6, 7, 8],
            cuts_10fps: vec![0, 255],
            motion_10fps: vec![10, 20],
            audio_20hz: vec![5, 6],
            updated_at_ms: 300,
        };
        upsert_video_sig(c, &sig).unwrap();
        assert_eq!(get_video_sig(c, ItemId(1)).unwrap().unwrap(), sig);

        // Review queue round-trip + lock filtering + trashed video exclusion in stats.
        upsert_review_proposal(
            c,
            &hash,
            ItemId(1),
            "stitch_segment",
            10_000,
            20_000,
            0,
            10_000,
            1_000_000,
            7800,
            1200,
            400,
        )
        .unwrap();
        assert_eq!(
            list_review_proposals_excluding_folders(c, 10, &[])
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            pool_stats_excluding_folders(c, &[]).unwrap().review_count,
            1
        );
        assert!(
            list_review_proposals_excluding_folders(c, 10, &[FolderId(10)])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            pool_stats_excluding_folders(c, &[FolderId(10)])
                .unwrap()
                .review_count,
            0
        );
        // Trashing the video hides the proposal from both listing and stats badge count.
        c.execute("UPDATE items SET trashed_at_ms = 999 WHERE id = 1", [])
            .unwrap();
        assert!(
            list_review_proposals_excluding_folders(c, 10, &[])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            pool_stats_excluding_folders(c, &[]).unwrap().review_count,
            0
        );
        assert_eq!(
            pool_stats_excluding_folders(c, &[FolderId(11)])
                .unwrap()
                .review_count,
            0
        );
        c.execute("UPDATE items SET trashed_at_ms = NULL WHERE id = 1", [])
            .unwrap();

        // Legacy library link migration.
        set_target(c, ItemId(1), &LinkTarget::Library(ItemId(2)), "clip", 500).unwrap();
        let moved =
            migrate_library_links_to_pool(c, ItemId(2), &hash, "clip.funscript", 600).unwrap();
        assert_eq!(moved, 1);
        let link = get_link(c, ItemId(1)).unwrap().unwrap();
        assert_eq!(link.target, Some(LinkTarget::Pool(hash)));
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
