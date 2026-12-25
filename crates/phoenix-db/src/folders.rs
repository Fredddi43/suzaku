//! Folder hierarchy CRUD, subtree traversal, pinning, and cover selection.

use std::collections::{HashMap, HashSet};

use phoenix_core::{EagleId, Folder, FolderId, ItemId, PhoenixError, Result};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params, params_from_iter};

use crate::PhoenixDb;

/// Chunk size for `IN (...)` probes so parameter counts stay small even on SQLite
/// builds with a low `SQLITE_MAX_VARIABLE_NUMBER`.
const EXISTENCE_PROBE_CHUNK: usize = 900;

/// Metadata scan of `folders` in canonical hierarchy order (`parent_id NULLS FIRST, sort_order, id`).
const LIST_FOLDERS_META_SQL: &str = "
    SELECT id, eagle_id, parent_id, name, description, tags_json,
           modified_at_ms, sort_order, cover_item_id, pinned, eagle_extra_json
    FROM folders
    ORDER BY parent_id NULLS FIRST, sort_order ASC, id ASC";

/// Total direct links per folder, satisfied by a streaming scan of `idx_item_folders_folder`.
const DIRECT_FOLDER_LINKS_SQL: &str = "
    SELECT folder_id, COUNT(*)
    FROM item_folders
    GROUP BY folder_id";

/// Trashed links per folder, driving from the partial covering index `idx_items_trashed` into
/// `item_folders`'s `(item_id, folder_id)` primary key (zero `items` table lookups).
const TRASHED_FOLDER_LINKS_SQL: &str = "
    SELECT ifo.folder_id, COUNT(*)
    FROM items i CROSS JOIN item_folders ifo ON ifo.item_id = i.id
    WHERE i.trashed_at_ms IS NOT NULL
    GROUP BY ifo.folder_id";

/// Unseen active links per folder, driving from the partial covering index
/// `idx_items_active_unseen` into `item_folders`'s `(item_id, folder_id)` primary key (zero
/// `items` table lookups).
const UNSEEN_ACTIVE_FOLDER_LINKS_SQL: &str = "
    SELECT ifo.folder_id, COUNT(*)
    FROM items i CROSS JOIN item_folders ifo ON ifo.item_id = i.id
    WHERE i.trashed_at_ms IS NULL AND i.seen = 0
    GROUP BY ifo.folder_id";

/// First `(position, item_id)` link per folder via one covering pass over `idx_item_folders_folder`
/// with zero temp sort.
const FIRST_ITEM_PER_FOLDER_SQL: &str = "
    SELECT folder_id, item_id
    FROM (
        SELECT folder_id, item_id,
               ROW_NUMBER() OVER (PARTITION BY folder_id ORDER BY position, item_id) AS rn
        FROM item_folders INDEXED BY idx_item_folders_folder
    )
    WHERE rn = 1";

/// Targeted fallback for the rare folder whose #1 item by `(position, item_id)` is trashed.
/// `CROSS JOIN items fi NOT INDEXED` keeps `idx_item_folders_folder` outermost even when
/// `sqlite_stat1` is stale after a bulk import.
const FALLBACK_FOLDER_COVER_SQL: &str = "
    SELECT fi.eagle_id
    FROM item_folders fifr CROSS JOIN items fi NOT INDEXED
        ON fi.id = fifr.item_id
    WHERE fifr.folder_id = ?1 AND fi.trashed_at_ms IS NULL
    ORDER BY fifr.position, fifr.item_id
    LIMIT 1";

pub trait FolderRepository {
    fn list_folders(&self) -> Result<Vec<Folder>>;
    /// [`list_folders`](Self::list_folders) plus each folder's resolved cover, in one WAL snapshot
    /// transaction.
    ///
    /// The cover is the item eagle id of the stored `cover_item_id` when that item exists and is
    /// not trashed, else of the folder's first active direct item by `(position, item_id)`, else
    /// `None`. Same rows and order as `list_folders`.
    fn list_folders_with_covers(&self) -> Result<Vec<(Folder, Option<EagleId>)>>;
    fn get_folder(&self, id: FolderId) -> Result<Option<Folder>>;
    fn upsert_folders_batch(&mut self, folders: &[Folder]) -> Result<usize>;
}

impl FolderRepository for PhoenixDb {
    fn list_folders(&self) -> Result<Vec<Folder>> {
        let _tx = self.begin_read_snapshot("begin list folders read transaction")?;
        list_folders_in_snapshot_with_hook(self.conn(), None)
    }

    fn list_folders_with_covers(&self) -> Result<Vec<(Folder, Option<EagleId>)>> {
        self.list_folders_with_covers_hook(None)
    }

    fn get_folder(&self, id: FolderId) -> Result<Option<Folder>> {
        self.get_folder_with_hook(id, None)
    }

    fn upsert_folders_batch(&mut self, folders: &[Folder]) -> Result<usize> {
        if folders.is_empty() {
            return Ok(0);
        }
        let tx = self
            .conn_mut()
            .transaction()
            .map_err(|e| PhoenixError::Storage(format!("begin folder upsert tx: {e}")))?;
        upsert_folders_in_tx(&tx, folders)?;
        tx.commit()
            .map_err(|e| PhoenixError::Storage(format!("commit folder upsert tx: {e}")))?;
        Ok(folders.len())
    }
}

impl PhoenixDb {
    fn list_folders_with_covers_hook(
        &self,
        after_meta: Option<&dyn Fn()>,
    ) -> Result<Vec<(Folder, Option<EagleId>)>> {
        let _tx = self.begin_read_snapshot("begin list folder covers read transaction")?;
        let folders = list_folders_in_snapshot_with_hook(self.conn(), after_meta)?;
        let covers = resolve_folder_covers_in_snapshot(self.conn(), &folders)?;
        Ok(folders
            .into_iter()
            .zip(covers)
            .map(|(folder, cover)| (folder, cover.map(EagleId)))
            .collect())
    }

    fn get_folder_with_hook(
        &self,
        id: FolderId,
        after_folder_row: Option<&dyn Fn()>,
    ) -> Result<Option<Folder>> {
        const SQL: &str = "
            SELECT f.id, f.eagle_id, f.parent_id, f.name, f.description, f.tags_json,
                   f.modified_at_ms, f.sort_order, f.cover_item_id, f.pinned, f.eagle_extra_json,
                   COUNT(ifr.item_id) FILTER (WHERE i.trashed_at_ms IS NULL) AS item_count,
                   COUNT(ifr.item_id) FILTER (WHERE i.trashed_at_ms IS NULL AND i.seen = 0)
                       AS unseen_count
            FROM folders f
            LEFT JOIN item_folders ifr ON ifr.folder_id = f.id
            LEFT JOIN items i ON i.id = ifr.item_id
            WHERE f.id = ?1
            GROUP BY f.id";

        let _tx = self.begin_read_snapshot("begin get folder read transaction")?;
        let row = {
            let mut stmt = self
                .conn()
                .prepare(SQL)
                .map_err(|e| PhoenixError::Storage(format!("prepare get folder: {e}")))?;
            stmt.query_row(params![i64::from(id.0)], FolderRow::from_row)
                .optional()
                .map_err(|e| PhoenixError::Storage(format!("query folder {}: {e}", id.0)))?
        };
        let Some(row) = row else {
            return Ok(None);
        };

        if let Some(hook) = after_folder_row {
            hook();
        }

        let mut folder = row.into_folder()?;
        if folder.cover_item_id.is_none() {
            folder.cover_item_id = latest_active_cover_item(self.conn(), id)?;
        }
        Ok(Some(folder))
    }
}

/// `schema_meta` key listing the Eagle folder ids the desktop's Eagle sync has seen in the root
/// `metadata.json` (one per line). An Eagle folder with no row that is listed here was deleted
/// in Suzaku.
pub const META_SEEN_FOLDERS: &str = "eagle_sync_seen_folders";

/// Writes an Eagle folder tree (the dense-id rows of `flatten_root_metadata`) onto the folders
/// already stored, matching by `eagle_id` and never by id.
///
/// The flattened ids (`1..N`) are positions in the Eagle tree, not database ids: writing them
/// as-is would overwrite a folder the user (or the desktop's live Eagle sync) created under the
/// same id, or fail `UNIQUE(eagle_id)` when the tree changed in the middle. Instead the whole
/// reconciliation runs in one `BEGIN IMMEDIATE` transaction: a folder whose Eagle id is stored
/// keeps its row id (and its local `pinned` / `cover_item_id`), a new one gets an id above
/// `MAX(id)` read once the write lock is held, so a concurrent writer can never share it.
///
/// A folder Suzaku deleted (an Eagle folder with no row that the sync already saw, see
/// [`META_SEEN_FOLDERS`]) is not re-created: its children attach to the nearest kept ancestor.
///
/// Returns flattened id -> stored id for every folder in `flat` that has a row afterwards, for
/// remapping item placement. A deleted folder maps to its nearest kept ancestor, or has no entry
/// when it was top level.
pub fn reconcile_eagle_folders(
    db: &mut PhoenixDb,
    flat: &[Folder],
) -> Result<HashMap<FolderId, FolderId>> {
    if flat.is_empty() {
        return Ok(HashMap::new());
    }
    let tx = db
        .conn_mut()
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| PhoenixError::Storage(format!("begin folder reconcile tx: {e}")))?;

    let mut by_eagle: HashMap<String, (FolderId, bool, Option<ItemId>)> = HashMap::new();
    let mut max_id: i64 = 0;
    {
        let mut stmt = tx
            .prepare("SELECT id, eagle_id, pinned, cover_item_id FROM folders")
            .map_err(|e| PhoenixError::Storage(format!("prepare folder reconcile scan: {e}")))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })
            .map_err(|e| PhoenixError::Storage(format!("scan folders: {e}")))?;
        for row in rows {
            let (id, eagle, pinned, cover) =
                row.map_err(|e| PhoenixError::Storage(format!("read folder row: {e}")))?;
            max_id = max_id.max(id);
            if let Some(eagle) = eagle {
                by_eagle.insert(
                    eagle,
                    (
                        FolderId(to_u32(id, "folder id")?),
                        pinned != 0,
                        match cover {
                            Some(c) => Some(ItemId(to_u32(c, "cover item id")?)),
                            None => None,
                        },
                    ),
                );
            }
        }
    }

    // Eagle folders earlier sync passes saw: one without a row was deleted in Suzaku.
    let seen: Option<HashSet<String>> = tx
        .query_row(
            "SELECT value FROM schema_meta WHERE key = ?1",
            [META_SEEN_FOLDERS],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| PhoenixError::Storage(format!("read seen folders: {e}")))?
        .map(|raw| {
            raw.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        });

    let mut next_id = u32::try_from(max_id)
        .ok()
        .and_then(|m| m.checked_add(1))
        .ok_or_else(|| PhoenixError::Storage("folder id space exhausted".into()))?;
    let mut flat_to_real: HashMap<FolderId, FolderId> = HashMap::with_capacity(flat.len());
    // Dropped (deleted in Suzaku): no row is written for these.
    let mut dropped: HashSet<FolderId> = HashSet::new();
    for folder in flat {
        let stored = folder
            .eagle_id
            .as_ref()
            .and_then(|eagle| by_eagle.get(&eagle.0))
            .map(|(id, _, _)| *id);
        let id = match stored {
            Some(id) => id,
            None => {
                let deleted_here = folder
                    .eagle_id
                    .as_ref()
                    .is_some_and(|eagle| seen.as_ref().is_some_and(|seen| seen.contains(&eagle.0)));
                if deleted_here {
                    dropped.insert(folder.id);
                    // Its children (and items) attach to the nearest kept ancestor.
                    if let Some(parent) = folder.parent_id.and_then(|p| flat_to_real.get(&p)) {
                        let parent = *parent;
                        flat_to_real.insert(folder.id, parent);
                    }
                    continue;
                }
                let id = FolderId(next_id);
                next_id = next_id
                    .checked_add(1)
                    .ok_or_else(|| PhoenixError::Storage("folder id space exhausted".into()))?;
                if let Some(eagle) = &folder.eagle_id {
                    // A repeated Eagle id in one tree reuses the first id it was given.
                    by_eagle.insert(eagle.0.clone(), (id, false, None));
                }
                id
            }
        };
        flat_to_real.insert(folder.id, id);
    }

    let rows: Vec<Folder> = flat
        .iter()
        .filter(|folder| !dropped.contains(&folder.id))
        .map(|folder| {
            let id = flat_to_real[&folder.id];
            let (pinned, cover_item_id) = folder
                .eagle_id
                .as_ref()
                .and_then(|eagle| by_eagle.get(&eagle.0))
                .map(|(_, pinned, cover)| (*pinned, *cover))
                .unwrap_or((false, None));
            Folder {
                id,
                parent_id: folder
                    .parent_id
                    .and_then(|parent| flat_to_real.get(&parent).copied()),
                pinned,
                cover_item_id,
                ..folder.clone()
            }
        })
        .collect();
    upsert_folders_in_tx(&tx, &rows)?;
    tx.commit()
        .map_err(|e| PhoenixError::Storage(format!("commit folder reconcile tx: {e}")))?;
    Ok(flat_to_real)
}

/// Returns the subtree rooted at `root`: the root folder itself and every folder
/// transitively below it, ordered by id.
///
/// Cycle-safe: the recursive CTE uses `UNION` (set semantics), so a row already
/// visited is never added again and a cyclic `parent_id` graph terminates.
pub fn list_descendant_folder_ids(db: &PhoenixDb, root: FolderId) -> Result<Vec<FolderId>> {
    const SQL: &str = "
        WITH RECURSIVE subtree(id) AS (
            SELECT id FROM folders WHERE id = ?1
            UNION
            SELECT f.id FROM folders f JOIN subtree s ON f.parent_id = s.id
        )
        SELECT id FROM subtree ORDER BY id";

    let mut stmt = db
        .conn()
        .prepare(SQL)
        .map_err(|e| PhoenixError::Storage(format!("prepare descendant CTE: {e}")))?;
    let rows = stmt
        .query_map(params![i64::from(root.0)], |row| row.get::<_, i64>(0))
        .map_err(|e| PhoenixError::Storage(format!("query descendant CTE: {e}")))?;
    let mut ids = Vec::new();
    for row in rows {
        let id = row.map_err(|e| PhoenixError::Storage(format!("read descendant CTE row: {e}")))?;
        ids.push(FolderId(to_u32(id, "folder id")?));
    }
    Ok(ids)
}

/// Raw projection of one `folders` row without item counts.
struct FolderMetaRow {
    id: i64,
    eagle_id: Option<String>,
    parent_id: Option<i64>,
    name: String,
    description: Option<String>,
    tags_json: String,
    modified_at_ms: i64,
    sort_order: i32,
    cover_item_id: Option<i64>,
    pinned: i64,
    eagle_extra_json: Option<String>,
}

impl FolderMetaRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            eagle_id: row.get(1)?,
            parent_id: row.get(2)?,
            name: row.get(3)?,
            description: row.get(4)?,
            tags_json: row.get(5)?,
            modified_at_ms: row.get(6)?,
            sort_order: row.get(7)?,
            cover_item_id: row.get(8)?,
            pinned: row.get(9)?,
            eagle_extra_json: row.get(10)?,
        })
    }

    fn into_folder(self) -> Result<Folder> {
        Ok(Folder {
            id: FolderId(to_u32(self.id, "folder id")?),
            eagle_id: self.eagle_id.map(EagleId),
            parent_id: match self.parent_id {
                Some(p) => Some(FolderId(to_u32(p, "parent folder id")?)),
                None => None,
            },
            name: self.name,
            description: self.description,
            tags: parse_tags(&self.tags_json)?,
            modified_at_ms: self.modified_at_ms,
            sort_order: self.sort_order,
            cover_item_id: match self.cover_item_id {
                Some(c) => Some(ItemId(to_u32(c, "cover item id")?)),
                None => None,
            },
            pinned: self.pinned != 0,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: self.eagle_extra_json,
        })
    }
}

fn query_folder_counts(
    conn: &Connection,
    sql: &str,
    what: &'static str,
) -> Result<HashMap<i64, i64>> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| PhoenixError::Storage(format!("prepare {what}: {e}")))?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| PhoenixError::Storage(format!("query {what}: {e}")))?;
    let mut map = HashMap::new();
    for row in rows {
        let (folder_id, count) =
            row.map_err(|e| PhoenixError::Storage(format!("read {what}: {e}")))?;
        map.insert(folder_id, count);
    }
    Ok(map)
}

fn lookup_active_item_eagles(conn: &Connection, item_ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut map = HashMap::with_capacity(item_ids.len());
    for chunk in item_ids.chunks(EXISTENCE_PROBE_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT id, eagle_id FROM items WHERE id IN ({placeholders}) AND trashed_at_ms IS NULL"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| PhoenixError::Storage(format!("prepare active item eagles: {e}")))?;
        let rows = stmt
            .query_map(params_from_iter(chunk.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| PhoenixError::Storage(format!("query active item eagles: {e}")))?;
        for row in rows {
            let (id, eagle_id) =
                row.map_err(|e| PhoenixError::Storage(format!("read active item eagle: {e}")))?;
            map.insert(id, eagle_id);
        }
    }
    Ok(map)
}

/// Loads all folders with exact `item_count` and `unseen_count` using only covering index scans
/// (zero random B-tree lookups into the `items` table). Caller must hold a snapshot transaction.
fn list_folders_in_snapshot_with_hook(
    conn: &Connection,
    after_meta: Option<&dyn Fn()>,
) -> Result<Vec<Folder>> {
    let mut folders = Vec::new();
    {
        let mut stmt = conn
            .prepare(LIST_FOLDERS_META_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare list folders meta: {e}")))?;
        let rows = stmt
            .query_map([], FolderMetaRow::from_row)
            .map_err(|e| PhoenixError::Storage(format!("query folders meta: {e}")))?;
        for row in rows {
            let row = row.map_err(|e| PhoenixError::Storage(format!("read folder meta: {e}")))?;
            folders.push(row.into_folder()?);
        }
    }
    if let Some(hook) = after_meta {
        hook();
    }
    if folders.is_empty() {
        return Ok(folders);
    }

    let direct_totals = query_folder_counts(conn, DIRECT_FOLDER_LINKS_SQL, "direct folder links")?;
    if direct_totals.is_empty() {
        return Ok(folders);
    }

    let trashed_items: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .map_err(|e| PhoenixError::Storage(format!("count trashed items: {e}")))?;
    let trashed_links = if trashed_items > 0 {
        query_folder_counts(conn, TRASHED_FOLDER_LINKS_SQL, "trashed folder links")?
    } else {
        HashMap::new()
    };

    let total_items: i64 = conn
        .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
        .map_err(|e| PhoenixError::Storage(format!("count total items: {e}")))?;
    let active_items = (total_items - trashed_items).max(0);
    let unseen_active_items: i64 = if active_items > 0 {
        conn.query_row(
            "SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NULL AND seen = 0",
            [],
            |row| row.get(0),
        )
        .map_err(|e| PhoenixError::Storage(format!("count unseen active items: {e}")))?
    } else {
        0
    };

    let all_active_unseen = active_items > 0 && unseen_active_items == active_items;
    let unseen_links = if unseen_active_items == 0 || all_active_unseen {
        HashMap::new()
    } else {
        query_folder_counts(
            conn,
            UNSEEN_ACTIVE_FOLDER_LINKS_SQL,
            "unseen active folder links",
        )?
    };

    for folder in &mut folders {
        let fid = i64::from(folder.id.0);
        let total = direct_totals.get(&fid).copied().unwrap_or(0);
        let trashed = trashed_links.get(&fid).copied().unwrap_or(0);
        let active = total.saturating_sub(trashed);
        folder.item_count = to_u32(active, "item count")?;
        let unseen = if all_active_unseen {
            active
        } else {
            unseen_links.get(&fid).copied().unwrap_or(0)
        };
        folder.unseen_count = to_u32(unseen, "unseen count")?;
    }

    Ok(folders)
}

/// Resolves each folder's cover eagle id (active stored `cover_item_id`, else first active direct
/// item by `(position, item_id)`) in batched lookups rather than per-folder correlated subqueries.
fn resolve_folder_covers_in_snapshot(
    conn: &Connection,
    folders: &[Folder],
) -> Result<Vec<Option<String>>> {
    let mut resolved: Vec<Option<String>> = vec![None; folders.len()];
    if folders.is_empty() {
        return Ok(resolved);
    }

    let mut stored_cover_ids: Vec<i64> = Vec::new();
    let mut seen_item_ids: HashSet<i64> = HashSet::new();
    for folder in folders {
        if let Some(cid) = folder.cover_item_id {
            let cid = i64::from(cid.0);
            if seen_item_ids.insert(cid) {
                stored_cover_ids.push(cid);
            }
        }
    }
    let mut active_eagles = lookup_active_item_eagles(conn, &stored_cover_ids)?;

    let mut needs_fallback: HashMap<i64, usize> = HashMap::new();
    for (idx, folder) in folders.iter().enumerate() {
        if let Some(cid) = folder.cover_item_id
            && let Some(eagle) = active_eagles.get(&i64::from(cid.0))
        {
            resolved[idx] = Some(eagle.clone());
            continue;
        }
        if folder.item_count > 0 {
            needs_fallback.insert(i64::from(folder.id.0), idx);
        }
    }
    if needs_fallback.is_empty() {
        return Ok(resolved);
    }

    let mut first_candidates: Vec<(usize, i64, i64)> = Vec::with_capacity(needs_fallback.len());
    let mut candidate_item_ids: Vec<i64> = Vec::new();
    {
        let mut stmt = conn
            .prepare(FIRST_ITEM_PER_FOLDER_SQL)
            .map_err(|e| PhoenixError::Storage(format!("prepare first item per folder: {e}")))?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
            .map_err(|e| PhoenixError::Storage(format!("query first item per folder: {e}")))?;
        for row in rows {
            let (folder_id, item_id) =
                row.map_err(|e| PhoenixError::Storage(format!("read first item per folder: {e}")))?;
            if let Some(&idx) = needs_fallback.get(&folder_id) {
                first_candidates.push((idx, folder_id, item_id));
                if seen_item_ids.insert(item_id) {
                    candidate_item_ids.push(item_id);
                }
            }
        }
    }

    if !candidate_item_ids.is_empty() {
        active_eagles.extend(lookup_active_item_eagles(conn, &candidate_item_ids)?);
    }

    let mut fallback_stmt = None;
    for (idx, folder_id, item_id) in first_candidates {
        if let Some(eagle) = active_eagles.get(&item_id) {
            resolved[idx] = Some(eagle.clone());
        } else {
            let stmt =
                match fallback_stmt {
                    Some(ref mut s) => s,
                    None => fallback_stmt.insert(conn.prepare(FALLBACK_FOLDER_COVER_SQL).map_err(
                        |e| PhoenixError::Storage(format!("prepare fallback folder cover: {e}")),
                    )?),
                };
            let cover: Option<String> = stmt
                .query_row(params![folder_id], |row| row.get(0))
                .optional()
                .map_err(|e| PhoenixError::Storage(format!("query fallback folder cover: {e}")))?;
            resolved[idx] = cover;
        }
    }

    Ok(resolved)
}

/// Raw projection of one `folders` row plus its live counts.
struct FolderRow {
    id: i64,
    eagle_id: Option<String>,
    parent_id: Option<i64>,
    name: String,
    description: Option<String>,
    tags_json: String,
    modified_at_ms: i64,
    sort_order: i32,
    cover_item_id: Option<i64>,
    pinned: i64,
    eagle_extra_json: Option<String>,
    item_count: i64,
    unseen_count: i64,
}

impl FolderRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            eagle_id: row.get(1)?,
            parent_id: row.get(2)?,
            name: row.get(3)?,
            description: row.get(4)?,
            tags_json: row.get(5)?,
            modified_at_ms: row.get(6)?,
            sort_order: row.get(7)?,
            cover_item_id: row.get(8)?,
            pinned: row.get(9)?,
            eagle_extra_json: row.get(10)?,
            item_count: row.get(11)?,
            unseen_count: row.get(12)?,
        })
    }

    fn into_folder(self) -> Result<Folder> {
        Ok(Folder {
            id: FolderId(to_u32(self.id, "folder id")?),
            eagle_id: self.eagle_id.map(EagleId),
            parent_id: match self.parent_id {
                Some(p) => Some(FolderId(to_u32(p, "parent folder id")?)),
                None => None,
            },
            name: self.name,
            description: self.description,
            tags: parse_tags(&self.tags_json)?,
            modified_at_ms: self.modified_at_ms,
            sort_order: self.sort_order,
            cover_item_id: match self.cover_item_id {
                Some(c) => Some(ItemId(to_u32(c, "cover item id")?)),
                None => None,
            },
            pinned: self.pinned != 0,
            unseen_count: to_u32(self.unseen_count, "unseen count")?,
            item_count: to_u32(self.item_count, "item count")?,
            eagle_extra_json: self.eagle_extra_json,
        })
    }
}

/// Upserts every folder inside `tx`, deferring `parent_id` until all rows exist so
/// out-of-order input (children before parents) and cyclic parent graphs both
/// succeed under `PRAGMA foreign_keys = ON`.
///
/// A folder id repeated in the batch keeps the last occurrence's values, matching
/// the `ON CONFLICT(id) DO UPDATE` semantics of the per-row upsert; earlier
/// occurrences are skipped so their stale parent links can never be relinked over
/// the final parent assignment.
pub fn upsert_folders_in_tx(tx: &Transaction<'_>, folders: &[Folder]) -> Result<()> {
    let mut last_index: HashMap<u32, usize> = HashMap::with_capacity(folders.len());
    for (i, folder) in folders.iter().enumerate() {
        last_index.insert(folder.id.0, i);
    }
    let folders: Vec<&Folder> = folders
        .iter()
        .enumerate()
        .filter(|(i, folder)| last_index.get(&folder.id.0) == Some(i))
        .map(|(_, folder)| folder)
        .collect();

    let ids: Vec<i64> = folders.iter().map(|f| i64::from(f.id.0)).collect();
    let mut existing: HashSet<i64> = HashSet::with_capacity(ids.len());
    for chunk in ids.chunks(EXISTENCE_PROBE_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT id FROM folders WHERE id IN ({placeholders})");
        let mut stmt = tx
            .prepare(&sql)
            .map_err(|e| PhoenixError::Storage(format!("prepare folder existence probe: {e}")))?;
        let rows = stmt
            .query_map(params_from_iter(chunk.iter()), |row| row.get::<_, i64>(0))
            .map_err(|e| PhoenixError::Storage(format!("query folder existence probe: {e}")))?;
        for row in rows {
            let id = row
                .map_err(|e| PhoenixError::Storage(format!("read folder existence probe: {e}")))?;
            existing.insert(id);
        }
    }

    let new_ids: HashSet<i64> = ids
        .iter()
        .copied()
        .filter(|id| !existing.contains(id))
        .collect();

    const UPSERT: &str = "
        INSERT INTO folders (id, eagle_id, parent_id, name, description, tags_json,
                             modified_at_ms, sort_order, cover_item_id, pinned, eagle_extra_json)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        ON CONFLICT(id) DO UPDATE SET
            eagle_id = excluded.eagle_id,
            parent_id = excluded.parent_id,
            name = excluded.name,
            description = excluded.description,
            tags_json = excluded.tags_json,
            modified_at_ms = excluded.modified_at_ms,
            sort_order = excluded.sort_order,
            cover_item_id = excluded.cover_item_id,
            pinned = excluded.pinned,
            eagle_extra_json = excluded.eagle_extra_json";

    let mut deferred_parents: Vec<(i64, i64)> = Vec::new();
    {
        let mut stmt = tx
            .prepare(UPSERT)
            .map_err(|e| PhoenixError::Storage(format!("prepare folder upsert: {e}")))?;
        for folder in folders {
            let id = i64::from(folder.id.0);
            let parent = folder.parent_id.map(|p| i64::from(p.0));
            let parent_is_new_in_batch = parent.is_some_and(|p| new_ids.contains(&p));
            let parent_for_insert = if parent_is_new_in_batch { None } else { parent };
            if let Some(p) = parent
                && new_ids.contains(&p)
            {
                deferred_parents.push((id, p));
            }
            let tags_json = serde_json::to_string(&folder.tags).map_err(|e| {
                PhoenixError::InvalidInput(format!("serialize folder {} tags: {e}", folder.id.0))
            })?;
            stmt.execute(params![
                id,
                folder.eagle_id.as_ref().map(|e| e.0.as_str()),
                parent_for_insert,
                folder.name.as_str(),
                folder.description.as_deref(),
                tags_json,
                folder.modified_at_ms,
                folder.sort_order,
                folder.cover_item_id.map(|c| i64::from(c.0)),
                if folder.pinned { 1 } else { 0 },
                folder.eagle_extra_json.as_deref(),
            ])
            .map_err(|e| PhoenixError::Storage(format!("upsert folder {}: {e}", folder.id.0)))?;
        }
    }

    if !deferred_parents.is_empty() {
        let mut stmt = tx
            .prepare("UPDATE folders SET parent_id = ?1 WHERE id = ?2")
            .map_err(|e| PhoenixError::Storage(format!("prepare folder parent relink: {e}")))?;
        for (id, parent) in deferred_parents {
            stmt.execute(params![parent, id])
                .map_err(|e| PhoenixError::Storage(format!("relink folder {id} parent: {e}")))?;
        }
    }
    Ok(())
}

/// Most recently created active (non-trashed) item in a folder, if any.
fn latest_active_cover_item(conn: &Connection, folder_id: FolderId) -> Result<Option<ItemId>> {
    const SQL: &str = "
        SELECT i.id
        FROM item_folders ifr
        JOIN items i ON i.id = ifr.item_id
        WHERE ifr.folder_id = ?1 AND i.trashed_at_ms IS NULL
        ORDER BY i.created_at_ms DESC, i.id DESC
        LIMIT 1";

    let mut stmt = conn
        .prepare(SQL)
        .map_err(|e| PhoenixError::Storage(format!("prepare cover fallback: {e}")))?;
    let id = stmt
        .query_row(params![i64::from(folder_id.0)], |row| row.get::<_, i64>(0))
        .optional()
        .map_err(|e| PhoenixError::Storage(format!("query cover fallback: {e}")))?;
    match id {
        Some(id) => Ok(Some(ItemId(to_u32(id, "cover item id")?))),
        None => Ok(None),
    }
}

/// Parses the `tags_json` column: a JSON array of tag names, tolerant of `''`.
fn parse_tags(tags_json: &str) -> Result<Vec<String>> {
    let trimmed = tags_json.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(trimmed).map_err(|e| {
        PhoenixError::InvalidInput(format!("folder tags_json is not a JSON array: {e}"))
    })
}

fn to_u32(value: i64, what: &str) -> Result<u32> {
    u32::try_from(value).map_err(|_| PhoenixError::Storage(format!("{what} out of range: {value}")))
}

/// Minimal row projection needed to build the library's password-protected folder topology.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderLockRow {
    pub id: FolderId,
    pub eagle_id: Option<String>,
    pub parent_id: Option<FolderId>,
    pub password_verifier: Option<String>,
}

/// Fast `EXISTS` substring probe indicating whether any `folders` row could carry an Eagle
/// `password` field (including unicode-escaped `\u...` keys), letting libraries with zero locked
/// folders avoid full-table JSON inspection.
pub fn has_password_protected_folder_candidates(conn: &Connection) -> Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM folders
             WHERE eagle_extra_json IS NOT NULL
               AND (instr(eagle_extra_json, 'password') > 0
                    OR instr(eagle_extra_json, '\\u') > 0)
         )",
    )
    .map_err(|e| PhoenixError::Storage(format!("prepare folder lock probe: {e}")))?
    .query_row([], |row| row.get(0))
    .map_err(|e| PhoenixError::Storage(format!("probe folder locks: {e}")))
}

/// Scans `folders` for password-lock topology metadata, short-circuiting to an empty `Vec` when
/// [`has_password_protected_folder_candidates`] is false.
pub fn scan_folder_lock_rows(conn: &Connection) -> Result<Vec<FolderLockRow>> {
    if !has_password_protected_folder_candidates(conn)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare_cached("SELECT id, eagle_id, parent_id, eagle_extra_json FROM folders")
        .map_err(|e| PhoenixError::Storage(format!("prepare folder lock scan: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| PhoenixError::Storage(format!("scan folder locks: {e}")))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, eagle_id, parent_id, extra) =
            row.map_err(|e| PhoenixError::Storage(format!("read folder lock row: {e}")))?;
        let password_verifier = extra
            .as_deref()
            .and_then(Folder::password_verifier_from_extra_json);
        out.push(FolderLockRow {
            id: FolderId(to_u32(id, "folder id")?),
            eagle_id,
            parent_id: match parent_id {
                Some(p) => Some(FolderId(to_u32(p, "parent folder id")?)),
                None => None,
            },
            password_verifier,
        });
    }
    Ok(out)
}

/// Returns every password-protected folder and all of its descendants in `conn`, ignoring any
/// interactive or session-level unlocks. Cycle-safe and short-circuits when no folder has a
/// password candidate.
pub fn all_protected_folder_ids_in_conn(conn: &Connection) -> Result<HashSet<FolderId>> {
    locked_folder_ids_in_conn(conn, &HashSet::new())
}

/// Returns every folder in `conn` that is still locked, itself or through an ancestor, while the
/// password-protected folders in `unlocked` are open.
pub fn locked_folder_ids_in_conn(
    conn: &Connection,
    unlocked: &HashSet<FolderId>,
) -> Result<HashSet<FolderId>> {
    let rows = scan_folder_lock_rows(conn)?;
    if rows.is_empty() {
        return Ok(HashSet::new());
    }
    let mut parents = HashMap::with_capacity(rows.len());
    let mut direct_protected = HashSet::new();
    for row in rows {
        parents.insert(row.id, row.parent_id);
        if row.password_verifier.is_some() {
            direct_protected.insert(row.id);
        }
    }
    let chains = phoenix_core::folder_lock::build_protected_chains(&parents, &direct_protected);
    Ok(
        phoenix_core::folder_lock::locked_folder_ids(&chains, unlocked)
            .into_iter()
            .collect(),
    )
}

/// Batched lock check: returns every id in `item_ids` that belongs to at least one folder in
/// `locked_folders`, using a single cached `json_each` SQLite query instead of O(N×P) queries.
pub fn locked_item_ids_among_in_conn(
    conn: &Connection,
    item_ids: &[ItemId],
    locked_folders: &[FolderId],
) -> Result<HashSet<ItemId>> {
    if item_ids.is_empty() || locked_folders.is_empty() {
        return Ok(HashSet::new());
    }
    let mut unique_items: Vec<u32> = item_ids.iter().map(|id| id.0).collect();
    unique_items.sort_unstable();
    unique_items.dedup();
    let mut unique_folders: Vec<u32> = locked_folders.iter().map(|f| f.0).collect();
    unique_folders.sort_unstable();
    unique_folders.dedup();
    let items_json = serde_json::to_string(&unique_items)
        .map_err(|e| PhoenixError::Storage(format!("encode lock-check item ids: {e}")))?;
    let folders_json = serde_json::to_string(&unique_folders)
        .map_err(|e| PhoenixError::Storage(format!("encode lock-check folder ids: {e}")))?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT DISTINCT item_id
             FROM item_folders
             WHERE item_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?1))
               AND folder_id IN (SELECT CAST(value AS INTEGER) FROM json_each(?2))",
        )
        .map_err(|e| PhoenixError::Storage(format!("prepare batch item lock check: {e}")))?;
    let rows = stmt
        .query_map(params![items_json, folders_json], |row| {
            row.get::<_, u32>(0)
        })
        .map_err(|e| PhoenixError::Storage(format!("query batch item lock check: {e}")))?;
    let mut locked = HashSet::new();
    for row in rows {
        let id =
            row.map_err(|e| PhoenixError::Storage(format!("read batch item lock row: {e}")))?;
        locked.insert(ItemId(id));
    }
    Ok(locked)
}

impl PhoenixDb {
    /// Batched lock check delegating to [`locked_item_ids_among_in_conn`].
    pub fn locked_item_ids_among(
        &self,
        item_ids: &[ItemId],
        locked_folders: &[FolderId],
    ) -> Result<HashSet<ItemId>> {
        locked_item_ids_among_in_conn(self.conn(), item_ids, locked_folders)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::EagleId;

    fn open_db() -> PhoenixDb {
        PhoenixDb::open_in_memory().expect("open in-memory db")
    }

    fn folder(id: u32, name: &str, parent: Option<u32>, sort_order: i32) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: Some(EagleId(format!("EAGLEF{id:07}"))),
            parent_id: parent.map(FolderId),
            name: name.to_string(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: None,
        }
    }

    #[test]
    fn reconcile_does_not_recreate_a_folder_the_sync_saw_and_suzaku_deleted() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        // The Eagle tree: A (kept) > B (deleted in Suzaku) > C, plus top-level D (also deleted).
        let mut a = folder(1, "A", None, 0);
        a.eagle_id = Some(EagleId("EAGLEA".into()));
        let mut b = folder(2, "B", Some(1), 0);
        b.eagle_id = Some(EagleId("EAGLEB".into()));
        let mut c = folder(3, "C", Some(2), 0);
        c.eagle_id = Some(EagleId("EAGLEC".into()));
        let mut d = folder(4, "D", None, 1);
        d.eagle_id = Some(EagleId("EAGLED".into()));
        let mut e = folder(5, "E", None, 2);
        e.eagle_id = Some(EagleId("EAGLEE".into()));
        // Stored: only A and C (B and D were deleted here). The sync saw A..D, not E.
        let mut stored_a = a.clone();
        stored_a.id = FolderId(10);
        let mut stored_c = c.clone();
        stored_c.id = FolderId(11);
        stored_c.parent_id = Some(FolderId(10));
        db.upsert_folders_batch(&[stored_a, stored_c])
            .expect("seed");
        db.conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)",
                params![META_SEEN_FOLDERS, "EAGLEA\nEAGLEB\nEAGLEC\nEAGLED\n"],
            )
            .unwrap();

        let flat = [a, b, c, d, e];
        let map = reconcile_eagle_folders(&mut db, &flat).expect("reconcile");
        let names: Vec<String> = db
            .list_folders()
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert!(
            !names.contains(&"B".to_string()),
            "deleted B stays deleted: {names:?}"
        );
        assert!(
            !names.contains(&"D".to_string()),
            "deleted D stays deleted: {names:?}"
        );
        assert!(
            names.contains(&"E".to_string()),
            "a folder new in Eagle is created"
        );
        assert_eq!(
            map[&FolderId(2)],
            FolderId(10),
            "B's items go to its kept ancestor"
        );
        assert!(
            !map.contains_key(&FolderId(4)),
            "a top-level deleted folder has no entry"
        );
        assert_eq!(map[&FolderId(3)], FolderId(11));
        // Without a recorded seen set (a first adoption) everything is created.
        let mut fresh = PhoenixDb::open_in_memory().expect("db");
        reconcile_eagle_folders(&mut fresh, &flat).expect("fresh");
        assert_eq!(fresh.list_folders().unwrap().len(), 5);
    }

    #[test]
    fn reconcile_matches_by_eagle_id_and_allocates_above_the_stored_ids() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        let mut user = folder(1, "mine", None, 0);
        user.eagle_id = None;
        let mut stored = folder(5, "stored", None, 1);
        stored.eagle_id = Some(EagleId("EAGLEX".into()));
        stored.pinned = true;
        stored.name = "old name".into();
        db.upsert_folders_batch(&[user, stored]).expect("seed");

        // Flattened ids are tree positions: 1 = new "A", 2 = "X" (stored as 5), child of A.
        let mut a = folder(1, "A", None, 0);
        a.eagle_id = Some(EagleId("EAGLEA".into()));
        let mut x = folder(2, "X", Some(1), 0);
        x.eagle_id = Some(EagleId("EAGLEX".into()));
        let map = reconcile_eagle_folders(&mut db, &[a, x.clone()]).expect("reconcile");
        assert_eq!(map[&FolderId(1)], FolderId(6), "new folder above MAX(id)");
        assert_eq!(map[&FolderId(2)], FolderId(5), "stored folder keeps its id");

        let all = db.list_folders().expect("list");
        let get = |id: u32| {
            all.iter()
                .find(|f| f.id == FolderId(id))
                .cloned()
                .expect("row")
        };
        assert_eq!(get(1).name, "mine", "the user's folder is untouched");
        assert_eq!(get(5).name, "X");
        assert!(get(5).pinned, "local state survives");
        assert_eq!(get(5).parent_id, Some(FolderId(6)));

        // The tree changes in the middle: a new sibling shifts every later flattened id. Nothing
        // collides and nothing is duplicated.
        let mut a = folder(1, "A", None, 0);
        a.eagle_id = Some(EagleId("EAGLEA".into()));
        let mut inserted = folder(2, "Inserted", None, 1);
        inserted.eagle_id = Some(EagleId("EAGLEN".into()));
        let mut x = folder(3, "X", Some(1), 0);
        x.eagle_id = Some(EagleId("EAGLEX".into()));
        let map = reconcile_eagle_folders(&mut db, &[a, inserted, x]).expect("second pass");
        assert_eq!(map[&FolderId(1)], FolderId(6));
        assert_eq!(map[&FolderId(2)], FolderId(7));
        assert_eq!(map[&FolderId(3)], FolderId(5));
        assert_eq!(db.list_folders().expect("list").len(), 4);
    }

    #[test]
    fn reconcile_while_another_connection_creates_folders_never_overwrites_them() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("folders-race.db");
        drop(PhoenixDb::open(&path).expect("create"));
        let other_path = path.clone();
        let other = std::thread::spawn(move || {
            let db = PhoenixDb::open(&other_path).expect("open");
            for n in 0..60 {
                db.conn()
                    .execute(
                        "INSERT INTO folders (name, modified_at_ms, sort_order, pinned)
                         VALUES (?1, 0, 0, 0)",
                        [format!("user {n}")],
                    )
                    .expect("user folder");
            }
        });
        let mut db = PhoenixDb::open(&path).expect("open");
        for round in 0..20u32 {
            let tree: Vec<Folder> = (1..=3u32)
                .map(|i| {
                    let mut f = folder(i, &format!("eagle {round}-{i}"), None, 0);
                    f.eagle_id = Some(EagleId(format!("EAGLER{i}")));
                    f
                })
                .collect();
            reconcile_eagle_folders(&mut db, &tree).expect("reconcile");
        }
        other.join().unwrap();
        let all = db.list_folders().expect("list");
        assert_eq!(
            all.len(),
            63,
            "60 user folders and 3 Eagle folders, none replaced"
        );
        assert_eq!(
            all.iter().filter(|f| f.name.starts_with("user ")).count(),
            60
        );
    }

    fn insert_item(db: &PhoenixDb, id: u32, seen: bool, trashed: bool, created_at_ms: i64) {
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms,
                                    modified_at_ms, seen, trashed_at_ms)
                 VALUES (?1, ?2, 'item', 'jpg', 'image', ?3, ?3, ?4, ?5)",
                params![
                    i64::from(id),
                    format!("EAGLEI{id:08}"),
                    created_at_ms,
                    if seen { 1 } else { 0 },
                    trashed.then_some(created_at_ms + 1),
                ],
            )
            .expect("insert item");
    }

    fn link(db: &PhoenixDb, item_id: u32, folder_id: u32) {
        db.conn()
            .execute(
                "INSERT INTO item_folders (item_id, folder_id) VALUES (?1, ?2)",
                params![i64::from(item_id), i64::from(folder_id)],
            )
            .expect("link item to folder");
    }

    #[test]
    fn upserts_out_of_order_nested_hierarchy_and_lists_in_order() {
        let mut db = open_db();
        let root = folder(1, "root", None, 0);
        let root2 = folder(2, "root2", None, 5);
        let child_a = folder(3, "a", Some(1), 2);
        let child_b = folder(4, "b", Some(1), 1);
        let child_c = folder(8, "c", Some(1), 1);
        let lvl3 = folder(5, "b1", Some(4), 0);
        let lvl4 = folder(6, "b1a", Some(5), 0);
        let lvl5 = folder(7, "b1a1", Some(6), 0);

        // Children listed before their parents on purpose.
        let batch = [lvl5, lvl4, lvl3, child_c, child_b, child_a, root2, root];
        assert_eq!(
            db.upsert_folders_batch(&batch).expect("upsert batch"),
            batch.len()
        );

        let listed = db.list_folders().expect("list folders");
        let ids: Vec<u32> = listed.iter().map(|f| f.id.0).collect();
        // Roots (NULL parent) first, then by parent id, then sort_order, then id.
        assert_eq!(ids, vec![1, 2, 4, 8, 3, 5, 6, 7]);

        // Parent-before-child references resolved despite the input order.
        assert_eq!(
            db.get_folder(FolderId(7)).unwrap().unwrap().parent_id,
            Some(FolderId(6))
        );
        assert_eq!(
            db.get_folder(FolderId(6)).unwrap().unwrap().parent_id,
            Some(FolderId(5))
        );
        assert_eq!(
            db.get_folder(FolderId(5)).unwrap().unwrap().parent_id,
            Some(FolderId(4))
        );
        assert_eq!(
            db.get_folder(FolderId(4)).unwrap().unwrap().parent_id,
            Some(FolderId(1))
        );
        assert_eq!(
            db.get_folder(FolderId(3)).unwrap().unwrap().parent_id,
            Some(FolderId(1))
        );
        assert_eq!(db.get_folder(FolderId(1)).unwrap().unwrap().parent_id, None);
        assert_eq!(db.get_folder(FolderId(99)).unwrap(), None);
    }

    #[test]
    fn upsert_updates_existing_row_and_round_trips_fields() {
        let mut db = open_db();
        let mut changed = folder(1, "before", None, 0);
        db.upsert_folders_batch(&[changed.clone()]).expect("insert");

        let extra = r##"{"color":"#aabbcc","custom":{"nested":[1,2,3]},"width":1920}"##;
        changed.name = "after".to_string();
        changed.description = Some("a set description".to_string());
        changed.tags = vec!["cosplay".to_string(), "maid".to_string()];
        changed.modified_at_ms = 42;
        changed.sort_order = 7;
        changed.pinned = true;
        changed.eagle_extra_json = Some(extra.to_string());
        db.upsert_folders_batch(&[changed]).expect("upsert");

        let got = db.get_folder(FolderId(1)).unwrap().unwrap();
        assert_eq!(got.name, "after");
        assert_eq!(got.description.as_deref(), Some("a set description"));
        assert_eq!(got.tags, vec!["cosplay".to_string(), "maid".to_string()]);
        assert_eq!(got.modified_at_ms, 42);
        assert_eq!(got.sort_order, 7);
        assert!(got.pinned);
        assert_eq!(got.eagle_id, Some(EagleId("EAGLEF0000001".to_string())));
        assert_eq!(got.eagle_extra_json.as_deref(), Some(extra));
        assert_eq!(
            db.list_folders().unwrap()[0].eagle_extra_json.as_deref(),
            Some(extra)
        );
    }

    #[test]
    fn counts_are_live_and_exclude_trashed_items() {
        let mut db = open_db();
        db.upsert_folders_batch(&[folder(1, "set", None, 0), folder(2, "other", None, 0)])
            .expect("upsert");

        insert_item(&db, 1, false, false, 1000); // active, unseen
        insert_item(&db, 2, true, false, 2000); // active, seen
        insert_item(&db, 3, false, true, 3000); // trashed
        insert_item(&db, 4, true, true, 4000); // trashed, seen
        insert_item(&db, 5, false, false, 5000); // active, unseen, in other folder
        for (item, fld) in [(1, 1), (2, 1), (3, 1), (4, 1), (5, 2)] {
            link(&db, item, fld);
        }

        let listed = db.list_folders().expect("list");
        assert_eq!(listed.len(), 2);
        let f1 = listed.iter().find(|f| f.id == FolderId(1)).unwrap();
        let f2 = listed.iter().find(|f| f.id == FolderId(2)).unwrap();
        assert_eq!((f1.item_count, f1.unseen_count), (2, 1));
        assert_eq!((f2.item_count, f2.unseen_count), (1, 1));

        let g1 = db.get_folder(FolderId(1)).unwrap().unwrap();
        let g2 = db.get_folder(FolderId(2)).unwrap().unwrap();
        assert_eq!((g1.item_count, g1.unseen_count), (2, 1));
        assert_eq!((g2.item_count, g2.unseen_count), (1, 1));
    }

    #[test]
    fn cover_falls_back_to_most_recent_active_item() {
        let mut db = open_db();
        db.upsert_folders_batch(&[folder(1, "set", None, 0)])
            .expect("upsert");

        insert_item(&db, 1, false, false, 1000);
        insert_item(&db, 2, false, false, 2000); // most recent active
        insert_item(&db, 3, false, true, 3000); // newer but trashed: skipped
        for item in [1, 2, 3] {
            link(&db, item, 1);
        }

        // list_folders keeps the raw (NULL) cover; get_folder falls back live.
        assert_eq!(db.list_folders().unwrap()[0].cover_item_id, None);
        let got = db.get_folder(FolderId(1)).unwrap().unwrap();
        assert_eq!(got.cover_item_id, Some(ItemId(2)));

        // An explicit cover wins over the fallback.
        let mut explicit = folder(1, "set", None, 0);
        explicit.cover_item_id = Some(ItemId(1));
        db.upsert_folders_batch(&[explicit]).expect("upsert");
        let got = db.get_folder(FolderId(1)).unwrap().unwrap();
        assert_eq!(got.cover_item_id, Some(ItemId(1)));
    }

    #[test]
    fn descendant_cte_covers_the_full_subtree() {
        let mut db = open_db();
        let f1 = folder(1, "root", None, 0);
        let f2 = folder(2, "a", Some(1), 0);
        let f3 = folder(3, "b", Some(2), 0);
        let f4 = folder(4, "c", Some(3), 0);
        let f5 = folder(5, "d", Some(4), 0);
        let f6 = folder(6, "e", Some(3), 0); // sibling branch of 4
        db.upsert_folders_batch(&[f4, f6, f2, f5, f3, f1])
            .expect("upsert");

        assert_eq!(
            list_descendant_folder_ids(&db, FolderId(1)).unwrap(),
            vec![
                FolderId(1),
                FolderId(2),
                FolderId(3),
                FolderId(4),
                FolderId(5),
                FolderId(6)
            ]
        );
        assert_eq!(
            list_descendant_folder_ids(&db, FolderId(3)).unwrap(),
            vec![FolderId(3), FolderId(4), FolderId(5), FolderId(6)]
        );
        assert_eq!(
            list_descendant_folder_ids(&db, FolderId(5)).unwrap(),
            vec![FolderId(5)]
        );
        assert_eq!(
            list_descendant_folder_ids(&db, FolderId(99)).unwrap(),
            Vec::<FolderId>::new()
        );
    }

    #[test]
    fn duplicate_ids_in_batch_keep_last_occurrence_parent() {
        let mut db = open_db();
        // First occurrence defers A under new B; the final occurrence has no parent.
        let mut a_first = folder(10, "first", Some(11), 0);
        let mut a_first_sibling = folder(11, "b", None, 0);
        let a_final = folder(10, "final", None, 0);
        db.upsert_folders_batch(&[a_first.clone(), a_first_sibling, a_final.clone()])
            .expect("upsert with dup");
        let a = db.get_folder(FolderId(10)).unwrap().unwrap();
        assert_eq!(a.parent_id, None);
        assert_eq!(a.name, "final");

        // The reverse: the final occurrence's deferred parent wins too.
        a_first.parent_id = None;
        a_first_sibling = folder(21, "b2", None, 0);
        let mut a_deferred = folder(20, "child", None, 0);
        a_deferred.parent_id = Some(FolderId(21));
        db.upsert_folders_batch(&[
            a_first,
            folder(20, "root", None, 0),
            a_deferred,
            a_first_sibling,
        ])
        .expect("upsert with dup");
        let a = db.get_folder(FolderId(20)).unwrap().unwrap();
        assert_eq!(a.parent_id, Some(FolderId(21)));
        assert_eq!(a.name, "child");
    }

    #[test]
    fn upsert_resolves_cycles_and_descendant_cte_terminates() {
        let mut db = open_db();
        let mut a = folder(10, "a", None, 0);
        let mut b = folder(11, "b", None, 0);
        a.parent_id = Some(FolderId(11));
        b.parent_id = Some(FolderId(10));
        db.upsert_folders_batch(&[a, b]).expect("upsert cycle");

        assert_eq!(
            db.get_folder(FolderId(10)).unwrap().unwrap().parent_id,
            Some(FolderId(11))
        );
        assert_eq!(
            db.get_folder(FolderId(11)).unwrap().unwrap().parent_id,
            Some(FolderId(10))
        );

        // Set-semantics UNION terminates on the cycle instead of looping.
        assert_eq!(
            list_descendant_folder_ids(&db, FolderId(10)).unwrap(),
            vec![FolderId(10), FolderId(11)]
        );
        assert_eq!(
            list_descendant_folder_ids(&db, FolderId(11)).unwrap(),
            vec![FolderId(10), FolderId(11)]
        );
    }

    fn link_at(db: &PhoenixDb, item_id: u32, folder_id: u32, position: i64) {
        db.conn()
            .execute(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?3)",
                params![i64::from(item_id), i64::from(folder_id), position],
            )
            .expect("link item to folder");
    }

    fn set_cover(db: &PhoenixDb, folder_id: u32, item_id: u32) {
        db.conn()
            .execute(
                "UPDATE folders SET cover_item_id = ?1 WHERE id = ?2",
                params![i64::from(item_id), i64::from(folder_id)],
            )
            .expect("set cover");
    }

    fn covers_by_folder(db: &PhoenixDb) -> Vec<(u32, Option<String>)> {
        db.list_folders_with_covers()
            .expect("list with covers")
            .into_iter()
            .map(|(folder, cover)| (folder.id.0, cover.map(|id| id.0)))
            .collect()
    }

    fn item_eagle(id: u32) -> Option<String> {
        Some(format!("EAGLEI{id:08}"))
    }

    #[test]
    fn list_folders_with_covers_resolves_stored_then_first_active_item() {
        let mut db = open_db();
        let folders: Vec<Folder> = (1..=8).map(|id| folder(id, "f", None, 0)).collect();
        db.upsert_folders_batch(&folders).expect("upsert");
        for id in 1..=12 {
            // Items 2, 5 and 9 are trashed.
            insert_item(
                &db,
                id,
                false,
                matches!(id, 2 | 5 | 9),
                1_000 + i64::from(id),
            );
        }
        // 1: stored cover beats the first item by position.
        link_at(&db, 1, 1, 0);
        link_at(&db, 3, 1, 1);
        set_cover(&db, 1, 3);
        // 2: trashed stored cover falls back to the first active item by position, skipping
        // a trashed item at the front.
        link_at(&db, 2, 2, 0);
        link_at(&db, 4, 2, 2);
        link_at(&db, 6, 2, 1);
        set_cover(&db, 2, 5);
        // 3: position ties break on item id.
        link_at(&db, 8, 3, 7);
        link_at(&db, 7, 3, 7);
        // 4: only trashed items, no stored cover.
        link_at(&db, 9, 4, 0);
        // 5: empty.
        // 6: empty, but an active stored cover outside the folder is still used.
        set_cover(&db, 6, 10);
        // 7: empty with a trashed stored cover.
        set_cover(&db, 7, 9);
        // 8: an item filed in several folders is a candidate in each of them.
        link_at(&db, 1, 8, 3);
        link_at(&db, 11, 8, 4);

        assert_eq!(
            covers_by_folder(&db),
            vec![
                (1, item_eagle(3)),
                (2, item_eagle(6)),
                (3, item_eagle(7)),
                (4, None),
                (5, None),
                (6, item_eagle(10)),
                (7, None),
                (8, item_eagle(1)),
            ]
        );
    }

    #[test]
    fn list_folders_with_covers_matches_list_folders_rows_and_order() {
        let mut db = open_db();
        db.upsert_folders_batch(&[
            folder(1, "root", None, 0),
            folder(2, "b", Some(1), 2),
            folder(3, "a", Some(1), 1),
            folder(4, "root2", None, 1),
        ])
        .expect("upsert");
        insert_item(&db, 1, true, false, 1);
        insert_item(&db, 2, false, false, 2);
        insert_item(&db, 3, false, true, 3);
        link(&db, 1, 2);
        link(&db, 2, 2);
        link(&db, 3, 2);
        link(&db, 2, 3);
        set_cover(&db, 4, 3);

        let plain = db.list_folders().expect("list");
        let with_covers: Vec<Folder> = db
            .list_folders_with_covers()
            .expect("list with covers")
            .into_iter()
            .map(|(folder, _)| folder)
            .collect();
        assert_eq!(with_covers, plain);
        let counts: Vec<(u32, u32, u32)> = plain
            .iter()
            .map(|f| (f.id.0, f.item_count, f.unseen_count))
            .collect();
        assert_eq!(counts, vec![(1, 0, 0), (4, 0, 0), (3, 1, 1), (2, 2, 1)]);
        // The stored id is reported as-is even when that item is trashed.
        assert_eq!(plain[1].cover_item_id, Some(ItemId(3)));
        assert_eq!(
            covers_by_folder(&db),
            vec![(1, None), (4, None), (3, item_eagle(2)), (2, item_eagle(1))]
        );
    }

    fn explain_plan(db: &PhoenixDb, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Vec<String> {
        let mut stmt = db
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("explain");
        stmt.query_map(args, |row| row.get::<_, String>(3))
            .expect("plan")
            .map(|row| row.expect("plan row"))
            .collect()
    }

    #[test]
    fn list_folders_queries_use_covering_indexes_with_and_without_analyze() {
        #[derive(Clone, Copy, Debug)]
        enum StatsMode {
            NoAnalyze,
            AnalyzeEmpty,
            AnalyzePopulated,
        }
        for mode in [
            StatsMode::NoAnalyze,
            StatsMode::AnalyzeEmpty,
            StatsMode::AnalyzePopulated,
        ] {
            let mut db = open_db();
            if matches!(mode, StatsMode::AnalyzeEmpty) {
                // Stale stats gathered on an empty DB before bulk import.
                db.conn().execute_batch("ANALYZE").expect("analyze empty");
            }
            db.upsert_folders_batch(&[folder(1, "f1", None, 0), folder(2, "f2", None, 1)])
                .expect("seed folders");
            for id in 1..=20 {
                insert_item(&db, id, id % 2 == 0, id == 20, 1000 + i64::from(id));
                link(&db, id, if id <= 10 { 1 } else { 2 });
            }
            if matches!(mode, StatsMode::AnalyzePopulated) {
                db.conn()
                    .execute_batch("ANALYZE")
                    .expect("analyze populated");
            }

            let direct_plan = explain_plan(&db, DIRECT_FOLDER_LINKS_SQL, &[]);
            assert!(
                direct_plan
                    .iter()
                    .any(|s| s.contains("COVERING INDEX idx_item_folders_folder")),
                "mode={mode:?} direct_plan={direct_plan:#?}"
            );
            assert!(
                !direct_plan.iter().any(|s| s.contains("TEMP B-TREE")),
                "mode={mode:?} direct folder links must stream without temp sort: {direct_plan:#?}"
            );

            let trashed_plan = explain_plan(&db, TRASHED_FOLDER_LINKS_SQL, &[]);
            assert!(
                trashed_plan
                    .iter()
                    .any(|s| s.contains("COVERING INDEX idx_items_trashed")),
                "mode={mode:?} trashed_plan={trashed_plan:#?}"
            );
            assert!(
                trashed_plan
                    .iter()
                    .any(|s| s.contains("SEARCH ifo USING PRIMARY KEY")),
                "mode={mode:?} trashed_plan={trashed_plan:#?}"
            );

            let unseen_plan = explain_plan(&db, UNSEEN_ACTIVE_FOLDER_LINKS_SQL, &[]);
            assert!(
                unseen_plan
                    .iter()
                    .any(|s| s.contains("COVERING INDEX idx_items_active_unseen")),
                "mode={mode:?} unseen_plan={unseen_plan:#?}"
            );
            assert!(
                unseen_plan
                    .iter()
                    .any(|s| s.contains("SEARCH ifo USING PRIMARY KEY")),
                "mode={mode:?} unseen_plan={unseen_plan:#?}"
            );

            let first_item_plan = explain_plan(&db, FIRST_ITEM_PER_FOLDER_SQL, &[]);
            assert!(
                first_item_plan
                    .iter()
                    .any(|s| s.contains("COVERING INDEX idx_item_folders_folder")),
                "mode={mode:?} first_item_plan={first_item_plan:#?}"
            );
            assert!(
                !first_item_plan.iter().any(|s| s.contains("TEMP B-TREE")),
                "mode={mode:?} first-item-per-folder must avoid temp sort: {first_item_plan:#?}"
            );

            let fallback_plan = explain_plan(&db, FALLBACK_FOLDER_COVER_SQL, &[&1i64]);
            assert!(
                fallback_plan
                    .iter()
                    .any(|s| s.contains("fifr USING COVERING INDEX idx_item_folders_folder")),
                "mode={mode:?} fallback_plan={fallback_plan:#?}"
            );
            assert!(
                fallback_plan
                    .iter()
                    .filter(|s| s.starts_with("SCAN fi") || s.starts_with("SEARCH fi "))
                    .all(|s| s.starts_with("SEARCH fi USING INTEGER PRIMARY KEY")),
                "mode={mode:?} fallback_plan={fallback_plan:#?}"
            );

            let active_count_plan = explain_plan(
                &db,
                "SELECT (SELECT COUNT(*) FROM items) - (SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NOT NULL)",
                &[],
            );
            assert!(
                active_count_plan
                    .iter()
                    .any(|s| s.contains("COVERING INDEX idx_items_trashed")),
                "mode={mode:?} active_count_plan={active_count_plan:#?}"
            );
            assert!(
                active_count_plan
                    .iter()
                    .filter(|s| s.contains("items"))
                    .all(|s| s.contains("COVERING INDEX")),
                "mode={mode:?} active item count must only scan covering indexes: {active_count_plan:#?}"
            );
        }
    }

    #[test]
    fn fallback_folder_cover_skips_trashed_first_item_and_picks_second_active_item() {
        let mut db = open_db();
        db.upsert_folders_batch(&[folder(1, "f1", None, 0)])
            .expect("seed folder");
        // #1 by (position, item_id) is trashed; #2 is active; #3 is also active.
        insert_item(&db, 10, false, true, 1000);
        insert_item(&db, 20, false, false, 2000);
        insert_item(&db, 30, false, false, 3000);
        link_at(&db, 10, 1, 0);
        link_at(&db, 20, 1, 1);
        link_at(&db, 30, 1, 2);

        let direct_fallback: Option<String> = db
            .conn()
            .query_row(FALLBACK_FOLDER_COVER_SQL, params![1i64], |r| r.get(0))
            .optional()
            .expect("fallback query");
        assert_eq!(direct_fallback, item_eagle(20));

        // Full list_folders_with_covers exercises the exact fallback branch and returns #2.
        assert_eq!(covers_by_folder(&db), vec![(1, item_eagle(20))]);
    }

    #[test]
    fn list_folders_with_covers_pins_wal_snapshot_and_works_inside_explicit_transaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("list-folders-snapshot.db");
        let mut writer = PhoenixDb::open(&path).expect("open writer");
        writer
            .upsert_folders_batch(&[folder(1, "set", None, 0)])
            .expect("seed folder");

        let reader = PhoenixDb::open_reader(&path).expect("open reader");
        assert!(reader.conn().is_autocommit());

        // Concurrent writer inserts an item after the folder metadata scan but before counts &
        // covers run. Because list_folders_with_covers holds a DEFERRED snapshot tx, the read
        // must observe the consistent pre-write snapshot (0 items, no cover).
        let writer_ref = &writer;
        let reader_ref = &reader;
        let snap = reader
            .list_folders_with_covers_hook(Some(&|| {
                assert!(!reader_ref.conn().is_autocommit());
                insert_item(writer_ref, 1, false, false, 1000);
                link(writer_ref, 1, 1);
            }))
            .expect("list snapshot");
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0.item_count, 0);
        assert_eq!(snap[0].0.unseen_count, 0);
        assert_eq!(snap[0].1, None);
        assert!(reader.conn().is_autocommit());

        // Subsequent read observes the committed item and its cover.
        let latest = reader.list_folders_with_covers().expect("latest");
        assert_eq!(latest[0].0.item_count, 1);
        assert_eq!(latest[0].0.unseen_count, 1);
        assert_eq!(latest[0].1, Some(EagleId("EAGLEI00000001".to_string())));

        // Inside an explicit caller transaction, list_folders_with_covers reuses it cleanly.
        let tx = rusqlite::Transaction::new_unchecked(
            reader.conn(),
            rusqlite::TransactionBehavior::Deferred,
        )
        .expect("explicit tx");
        let _: i64 = reader
            .conn()
            .query_row("SELECT COUNT(*) FROM folders", [], |r| r.get(0))
            .expect("pin snapshot");
        insert_item(&writer, 2, true, false, 2000);
        link(&writer, 2, 1);
        let in_tx = reader.list_folders_with_covers().expect("in tx");
        assert_eq!(in_tx[0].0.item_count, 1);
        assert!(!reader.conn().is_autocommit());
        drop(tx);
        assert!(reader.conn().is_autocommit());
    }

    #[test]
    fn get_folder_pins_wal_snapshot_and_works_inside_explicit_transaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("get-folder-snapshot.db");
        let mut writer = PhoenixDb::open(&path).expect("open writer");
        writer
            .upsert_folders_batch(&[folder(1, "set", None, 0)])
            .expect("seed folder");

        let reader = PhoenixDb::open_reader(&path).expect("open reader");
        assert!(reader.conn().is_autocommit());

        // Case 1: folder is empty when query 1 runs; writer inserts item 1 right before the
        // fallback cover query. Without a WAL snapshot tx, get_folder would return a torn
        // item_count == 0 alongside cover_item_id == Some(ItemId(1)).
        let writer_ref = &writer;
        let reader_ref = &reader;
        let empty_snap = reader
            .get_folder_with_hook(
                FolderId(1),
                Some(&|| {
                    assert!(
                        !reader_ref.conn().is_autocommit(),
                        "get_folder must hold a snapshot transaction across multi-statement reads"
                    );
                    insert_item(writer_ref, 1, false, false, 1000);
                    link(writer_ref, 1, 1);
                }),
            )
            .expect("get_folder empty snap")
            .expect("folder exists");
        assert_eq!(empty_snap.item_count, 0);
        assert_eq!(empty_snap.unseen_count, 0);
        assert_eq!(empty_snap.cover_item_id, None);
        assert!(
            reader.conn().is_autocommit(),
            "get_folder must release its snapshot transaction on return"
        );

        // Case 2: folder has item 1; writer adds newer item 2 right before the fallback cover
        // query. get_folder must still see item_count == 1 and cover_item_id == Some(ItemId(1)).
        let one_item_snap = reader
            .get_folder_with_hook(
                FolderId(1),
                Some(&|| {
                    assert!(!reader_ref.conn().is_autocommit());
                    insert_item(writer_ref, 2, true, false, 2000);
                    link(writer_ref, 2, 1);
                }),
            )
            .expect("get_folder one-item snap")
            .expect("folder exists");
        assert_eq!(one_item_snap.item_count, 1);
        assert_eq!(one_item_snap.unseen_count, 1);
        assert_eq!(one_item_snap.cover_item_id, Some(ItemId(1)));
        assert!(reader.conn().is_autocommit());

        // Next autocommit read observes both items and item 2 as the newest cover.
        let latest = reader
            .get_folder(FolderId(1))
            .expect("latest get_folder")
            .expect("exists");
        assert_eq!(latest.item_count, 2);
        assert_eq!(latest.unseen_count, 1);
        assert_eq!(latest.cover_item_id, Some(ItemId(2)));

        // Missing folder returns None and leaves autocommit intact.
        assert!(reader.get_folder(FolderId(999)).expect("missing").is_none());
        assert!(reader.conn().is_autocommit());

        // Calling get_folder inside an explicit transaction reuses the caller's snapshot
        // without nested-transaction errors and leaves the caller's transaction open.
        let tx = rusqlite::Transaction::new_unchecked(
            reader.conn(),
            rusqlite::TransactionBehavior::Deferred,
        )
        .expect("begin explicit deferred tx");
        let _: i64 = reader
            .conn()
            .query_row("SELECT COUNT(*) FROM folders", [], |r| r.get(0))
            .expect("pin caller snapshot");
        insert_item(&writer, 3, false, false, 3000);
        link(&writer, 3, 1);

        let in_tx = reader
            .get_folder(FolderId(1))
            .expect("get_folder in explicit tx")
            .expect("exists");
        assert_eq!(in_tx.item_count, 2);
        assert_eq!(in_tx.unseen_count, 1);
        assert_eq!(in_tx.cover_item_id, Some(ItemId(2)));
        assert!(
            !reader.conn().is_autocommit(),
            "caller's explicit transaction must remain open"
        );
        drop(tx);
        assert!(reader.conn().is_autocommit());

        let after_tx = reader
            .get_folder(FolderId(1))
            .expect("post-tx get_folder")
            .expect("exists");
        assert_eq!(after_tx.item_count, 3);
        assert_eq!(after_tx.unseen_count, 2);
        assert_eq!(after_tx.cover_item_id, Some(ItemId(3)));
    }

    #[test]
    fn shared_protected_folder_scan_and_batched_locked_item_queries_handle_nested_trees() {
        let mut db = open_db();
        let mut public = folder(1, "Public", None, 0);
        public.eagle_extra_json = Some(r##"{"color":"#abcdef"}"##.into());
        let mut vault = folder(2, "Vault", None, 1);
        vault.eagle_extra_json = Some(r#"{"password":"secret"}"#.into());
        let plain_child = folder(3, "Child", Some(2), 0);
        let mut nested_vault = folder(4, "Nested", Some(3), 0);
        // Unicode-escaped key must still be detected by the candidate probe.
        nested_vault.eagle_extra_json = Some(r#"{"\u0070assword":"inner"}"#.into());
        let deep_leaf = folder(5, "Leaf", Some(4), 0);
        let mut blank_pw = folder(6, "BlankPw", None, 2);
        blank_pw.eagle_extra_json = Some(r#"{"password":"   "}"#.into());

        db.upsert_folders_batch(&[
            public,
            vault,
            plain_child,
            nested_vault,
            deep_leaf,
            blank_pw,
        ])
        .expect("seed folders");

        assert!(has_password_protected_folder_candidates(db.conn()).expect("probe"));
        let all_protected = all_protected_folder_ids_in_conn(db.conn()).expect("all protected");
        assert_eq!(
            all_protected,
            HashSet::from([FolderId(2), FolderId(3), FolderId(4), FolderId(5)])
        );

        for id in 10..=15 {
            insert_item(&db, id, false, false, 1000 + i64::from(id));
        }
        link(&db, 10, 1); // public only
        link(&db, 11, 2); // vault
        link(&db, 12, 3); // child of vault
        link(&db, 13, 1); // public + deep leaf (multi-folder membership -> locked!)
        link(&db, 13, 5);
        link(&db, 14, 6); // blank password -> unlocked
        link(&db, 15, 4); // nested vault

        let protected_vec: Vec<FolderId> = all_protected.into_iter().collect();
        let locked_items = db
            .locked_item_ids_among(
                &[
                    ItemId(10),
                    ItemId(11),
                    ItemId(12),
                    ItemId(13),
                    ItemId(14),
                    ItemId(15),
                    ItemId(11), // duplicate input id
                ],
                &protected_vec,
            )
            .expect("batch locked items");
        assert_eq!(
            locked_items,
            HashSet::from([ItemId(11), ItemId(12), ItemId(13), ItemId(15)])
        );

        // Empty inputs short-circuit cleanly.
        assert!(
            db.locked_item_ids_among(&[], &protected_vec)
                .expect("empty items")
                .is_empty()
        );
        assert!(
            db.locked_item_ids_among(&[ItemId(11)], &[])
                .expect("empty folders")
                .is_empty()
        );
    }
}
