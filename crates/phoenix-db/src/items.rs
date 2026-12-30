//! Item CRUD, batch upsert (for 1.5M+ Eagle adopt), 30-day trash purge (D23), and FTS5 queries.

use std::collections::{HashMap, HashSet};

use phoenix_core::{
    ColorSwatch, ContentRating, EagleId, FolderId, Item, ItemId, MediaKind, PhoenixError,
    Provenance, Result, TagAssignment, TagId, clamp_rating, normalize_ext,
};
use rusqlite::{OptionalExtension, Transaction};

use crate::PhoenixDb;

/// Maximum number of items written in a single transaction (10k/tx for Eagle adopt).
const BATCH_CHUNK_SIZE: usize = 10_000;

pub trait ItemRepository {
    fn get_item(&self, id: ItemId) -> Result<Option<Item>>;
    fn upsert_items_batch(&mut self, items: &[Item]) -> Result<usize>;
    fn count_items(&self, include_trashed: bool) -> Result<u64>;
    fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<ItemId>>;
    /// Permanently removes items whose `trashed_at_ms <= cutoff_ms` (D23 30-day retention).
    fn purge_expired_trash(&mut self, cutoff_ms: i64) -> Result<u64>;
}

fn storage(ctx: &'static str) -> impl Fn(rusqlite::Error) -> PhoenixError {
    move |e| PhoenixError::Storage(format!("{ctx}: {e}"))
}

/// Allocate once per metadata write, after BEGIN IMMEDIATE. Sync advances by
/// (modified_at_ms, id), so even an edit to a lower ID must sort after the
/// last visible page. MAX uses the modification-time index.
pub fn next_item_stamp(conn: &rusqlite::Connection, requested: i64) -> Result<i64> {
    let latest: Option<i64> = conn
        .query_row("SELECT MAX(modified_at_ms) FROM items", [], |row| {
            row.get(0)
        })
        .map_err(storage("read item sync timestamp"))?;
    let next = latest
        .unwrap_or_default()
        .checked_add(1)
        .ok_or_else(|| PhoenixError::InvalidInput("Item timestamp out of range".into()))?;
    Ok(requested.max(next))
}

/// SQL condition (over `items`): the row came from the Eagle library — its stored Eagle JSON
/// carries a `lastModified`. Suzaku uploads and imports have none.
#[macro_export]
#[doc(hidden)]
macro_rules! eagle_origin_sql {
    () => {
        "(eagle_extra_json IS NOT NULL AND json_valid(eagle_extra_json)
          AND json_extract(eagle_extra_json, '$.lastModified') IS NOT NULL)"
    };
}

/// [`eagle_origin_sql!`] as a constant.
pub const EAGLE_ORIGIN_SQL: &str = eagle_origin_sql!();

/// SQL condition (over `items`) for trash a purge may delete: everything in the trash **except**
/// trash that is still Eagle's — an Eagle item ([`EAGLE_ORIGIN_SQL`], the notion the sync's
/// `mark_missing_in_tx` uses) in the trash whose trash state the user never edited (trash bit 16
/// of `suzaku_edited` clear) and whose Eagle files are not known to be gone (missing bit 32
/// clear): Eagle's own trash mirrored in. That trash is Eagle's to empty.
///
/// An item the sync flagged missing (bit 32: its Eagle file or folder is gone for good) *is*
/// purgeable: without that it would sit in the Suzaku trash forever. The re-importable
/// tombstone of migration 0008 brings such an item back if it ever reappears in Eagle. Items
/// the user trashed and items that never came from Eagle stay purgeable too. The 30-day purge
/// and Empty Trash both apply this.
pub const PURGEABLE_TRASH_SQL: &str = concat!(
    "NOT ((suzaku_edited & 48) = 0 AND ",
    eagle_origin_sql!(),
    ")"
);

/// What [`purge_trash_in_tx`] deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrashPurge {
    /// Eagle ids of the deleted rows, for removing Suzaku's own `uploads/<id>.info` copies.
    pub eagle_ids: Vec<String>,
    /// Item rows deleted (their tag, palette and folder edges cascade; a tombstone is kept).
    pub rows_deleted: usize,
    /// Trashed items in the whole library (not only `only`) left alone because they are still
    /// in Eagle's own trash (see [`PURGEABLE_TRASH_SQL`]): they are Eagle's to empty.
    pub kept_synced: usize,
}

/// Permanently deletes trashed items inside the caller's write transaction: every purgeable
/// trashed item (see [`PURGEABLE_TRASH_SQL`]), or only those among `only`. An id in `only` that
/// is not in the trash is never touched. Shared by the desktop's Empty Trash and the daemon's
/// permanent-delete routes, so both delete exactly the same rows.
pub fn purge_trash_in_tx(conn: &rusqlite::Connection, only: Option<&[i64]>) -> Result<TrashPurge> {
    purge_trash_scoped_in_tx(conn, only, true)
}

/// Same as [`purge_trash_in_tx`], allowing scoped callers (such as `POST /api/item/deletePermanently`)
/// that do not report whole-library `kept_synced` counts to skip the full-trash JSON count query.
pub fn purge_trash_scoped_in_tx(
    conn: &rusqlite::Connection,
    only: Option<&[i64]>,
    count_kept_synced: bool,
) -> Result<TrashPurge> {
    let err = |what: &'static str| {
        move |e: rusqlite::Error| PhoenixError::Storage(format!("{what}: {e}"))
    };
    // Populate the temp scope table in a single batched `json_each` statement.
    let scope = if let Some(ids) = only {
        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS empty_trash_scope (id INTEGER PRIMARY KEY);
             DELETE FROM empty_trash_scope;",
        )
        .map_err(err("prepare purge scope"))?;
        if !ids.is_empty() {
            let ids_json = serde_json::to_string(ids)
                .map_err(|e| PhoenixError::Storage(format!("encode purge scope: {e}")))?;
            conn.prepare_cached(
                "INSERT OR IGNORE INTO empty_trash_scope (id) SELECT value FROM json_each(?1)",
            )
            .and_then(|mut s| s.execute([ids_json]))
            .map_err(err("fill purge scope"))?;
        }
        " AND id IN (SELECT id FROM empty_trash_scope)"
    } else {
        ""
    };
    let kept_synced = if count_kept_synced {
        conn.prepare_cached(&format!(
            "SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NOT NULL
             AND NOT {PURGEABLE_TRASH_SQL}"
        ))
        .and_then(|mut s| s.query_row([], |r| r.get::<_, usize>(0)))
        .map_err(err("count kept trash"))?
    } else {
        0
    };
    let eagle_ids: Vec<String> = conn
        .prepare_cached(&format!(
            "DELETE FROM items WHERE trashed_at_ms IS NOT NULL AND {PURGEABLE_TRASH_SQL}{scope}
             RETURNING eagle_id"
        ))
        .and_then(|mut stmt| {
            stmt.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(err("purge trash"))?;
    let rows_deleted = eagle_ids.len();
    if only.is_some() {
        conn.execute_batch("DELETE FROM empty_trash_scope;")
            .map_err(err("clear purge scope"))?;
    }
    Ok(TrashPurge {
        eagle_ids,
        rows_deleted,
        kept_synced,
    })
}

/// Inserts one brand-new item inside the caller's transaction. A plain `INSERT`: an `id` or
/// `eagle_id` that already exists is an error, never an overwrite of another item.
pub fn insert_new_item_in_tx(tx: &Transaction<'_>, item: &Item) -> Result<()> {
    write_item(tx, item, false)
}

/// The next free item id: one above every live row *and* every tombstone, so a deleted id never
/// comes back as a different item (sync clients key on it). Both reads are index lookups
/// (`items` primary key, `idx_deleted_items_item_id`).
///
/// Only meaningful inside a write transaction that took the write lock first
/// (`BEGIN IMMEDIATE`): read it, insert with [`insert_new_item_in_tx`] and commit in that one
/// transaction, so no other process can take the id in between. Never read it outside one.
pub fn next_free_item_id_in_tx(conn: &rusqlite::Connection) -> Result<u32> {
    let max: i64 = conn
        .query_row(
            "SELECT MAX(COALESCE((SELECT MAX(id) FROM items), 0),
                        COALESCE((SELECT MAX(item_id) FROM deleted_items), 0))",
            [],
            |row| row.get(0),
        )
        .map_err(storage("read max item id"))?;
    u32::try_from(max + 1)
        .map_err(|_| PhoenixError::Storage("item id space exhausted (u32::MAX)".into()))
}

/// Allocates the next free id and inserts `item` under it in one `BEGIN IMMEDIATE` transaction
/// (a plain `INSERT`: it can fail, it can never overwrite another item). `item.id` is ignored.
/// Use this for every brand-new item written outside the Eagle sync.
pub fn insert_item_allocating_id(db: &mut PhoenixDb, item: &Item) -> Result<ItemId> {
    let tx = db
        .conn_mut()
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(storage("begin item insert transaction"))?;
    let mut item = item.clone();
    item.id = ItemId(next_free_item_id_in_tx(&tx)?);
    insert_new_item_in_tx(&tx, &item)?;
    tx.commit().map_err(storage("commit item insert"))?;
    Ok(item.id)
}

pub mod adoption;
pub use adoption::{write_adopted_eagle_items, write_adopted_items};

/// Inserts or fully replaces one item (and its join rows) inside the caller's transaction.
pub fn upsert_item_in_tx(tx: &Transaction<'_>, item: &Item) -> Result<()> {
    write_item(tx, item, true)
}

/// Update only fields editable by a metadata request with unchanged folders.
/// The previous assignments must be read in this write transaction. Replacing
/// all joins on a seen/favourite edit would mark the item for outgoing sync.
pub fn update_metadata_in_tx(
    tx: &Transaction<'_>,
    item: &Item,
    previous_tags: &[TagAssignment],
) -> Result<()> {
    let mut text = None;
    if item.tags != previous_tags {
        text = Some(item_tags_text(tx, item)?);
        let keep: HashSet<_> = item.tags.iter().map(|tag| tag.tag_id).collect();
        for old in previous_tags {
            if !keep.contains(&old.tag_id) {
                tx.execute(
                    "DELETE FROM item_tags WHERE item_id=?1 AND tag_id=?2",
                    [item.id.0, old.tag_id.0],
                )
                .map_err(storage("remove metadata tag"))?;
            }
        }
        let mut save = tx.prepare_cached(
            "INSERT INTO item_tags(item_id,tag_id,suggested,source,updated_at_ms,confidence_bps)
             VALUES(?1,?2,?3,?4,?5,?6)
             ON CONFLICT(item_id,tag_id) DO UPDATE SET
               suggested=excluded.suggested,source=excluded.source,
               updated_at_ms=excluded.updated_at_ms,confidence_bps=excluded.confidence_bps",
        ).map_err(storage("prepare metadata tags"))?;
        // get_item returns tags in ascending ID order. An unsorted input
        // still produces the same assignments through the conflict clause.
        for tag in &item.tags {
            if let Ok(at) = previous_tags.binary_search_by_key(&tag.tag_id.0, |old| old.tag_id.0)
                && &previous_tags[at] == tag
            {
                continue;
            }
            save.execute(rusqlite::params![
                item.id.0,
                tag.tag_id.0,
                tag.suggested,
                tag.provenance.source,
                tag.provenance.updated_at_ms,
                tag.provenance.confidence_bps,
            ])
            .map_err(storage("save metadata tag"))?;
        }
    }
    let affected = tx
        .execute(
            "UPDATE items SET name=?2,modified_at_ms=?3,rating=?4,favourite=?5,seen=?6,
         trashed_at_ms=?7,url=?8,annotation=?9,tags_text=COALESCE(?10,tags_text)
         WHERE id=?1",
            rusqlite::params![
                item.id.0,
                item.name,
                item.modified_at_ms,
                clamp_rating(item.rating),
                item.favourite,
                item.seen,
                item.trashed_at_ms,
                item.url,
                item.annotation,
                text,
            ],
        )
        .map_err(storage("update item metadata"))?;
    if affected != 1 {
        return Err(PhoenixError::NotFound(format!("item {}", item.id.0)));
    }
    Ok(())
}

macro_rules! item_insert_sql {
    () => {
        "INSERT INTO items (
             id, eagle_id, name, ext, kind, size_bytes, width, height, duration_ms,
             created_at_ms, modified_at_ms, rating, content_rating, favourite, seen,
             trashed_at_ms, url, annotation, tags_text, blake3_hash, phash, thumbhash,
             eagle_extra_json
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
             ?18, ?19, ?20, ?21, ?22, ?23
         )"
    };
}

const ITEM_INSERT_SQL: &str = item_insert_sql!();

const ITEM_UPSERT_SQL: &str = concat!(
    item_insert_sql!(),
    "
         ON CONFLICT(id) DO UPDATE SET
             eagle_id = excluded.eagle_id,
             name = excluded.name,
             ext = excluded.ext,
             kind = excluded.kind,
             size_bytes = excluded.size_bytes,
             width = excluded.width,
             height = excluded.height,
             duration_ms = excluded.duration_ms,
             created_at_ms = excluded.created_at_ms,
             modified_at_ms = excluded.modified_at_ms,
             rating = excluded.rating,
             content_rating = excluded.content_rating,
             favourite = excluded.favourite,
             seen = excluded.seen,
             trashed_at_ms = excluded.trashed_at_ms,
             url = excluded.url,
             annotation = excluded.annotation,
             tags_text = excluded.tags_text,
             blake3_hash = excluded.blake3_hash,
             phash = excluded.phash,
             thumbhash = excluded.thumbhash,
             eagle_extra_json = excluded.eagle_extra_json"
);

fn write_item(tx: &Transaction<'_>, item: &Item, overwrite: bool) -> Result<()> {
    write_item_cached(tx, item, overwrite, None)
}

pub(crate) fn write_item_cached(
    tx: &Transaction<'_>,
    item: &Item,
    overwrite: bool,
    tag_cache: Option<&mut HashMap<u32, String>>,
) -> Result<()> {
    let ext = normalize_ext(&item.ext);
    let rating = clamp_rating(item.rating);
    let tags_text = item_tags_text_cached(tx, item, tag_cache)?;

    // Eagle's `comments` live in `item_comments`, not in the stored extra JSON.
    let eagle_comments = item.eagle_extra_json.as_deref().and_then(|raw| {
        crate::comments::split_eagle_comments(raw, item.id, phoenix_core::now_ms())
    });
    let extra_json = match &eagle_comments {
        Some((rest, _)) => rest.as_deref(),
        None => item.eagle_extra_json.as_deref(),
    };

    let sql = if overwrite {
        ITEM_UPSERT_SQL
    } else {
        ITEM_INSERT_SQL
    };
    tx.prepare_cached(sql)
        .and_then(|mut stmt| {
            stmt.execute(rusqlite::params![
                item.id.0 as i64,
                item.eagle_id.0,
                item.name,
                ext,
                item.kind.as_str(),
                item.size_bytes as i64,
                item.width as i64,
                item.height as i64,
                item.duration_ms.map(|d| d as i64),
                item.created_at_ms,
                item.modified_at_ms,
                rating as i64,
                item.content_rating.as_str(),
                item.favourite as i64,
                item.seen as i64,
                item.trashed_at_ms,
                item.url.as_deref(),
                item.annotation.as_deref(),
                tags_text,
                item.blake3_hash.as_ref().map(|h| h.as_slice()),
                item.phash.map(|p| p as i64),
                item.thumbhash.as_deref(),
                extra_json,
            ])
        })
        .map_err(storage(if overwrite {
            "upsert item row"
        } else {
            "insert item row"
        }))?;
    if let Some((_, comments)) = &eagle_comments {
        crate::comments::replace_from_eagle(tx, item.id, comments)?;
    }

    let item_id_i64 = item.id.0 as i64;
    if overwrite {
        tx.prepare_cached("DELETE FROM item_folders WHERE item_id = ?1")
            .and_then(|mut s| s.execute([item_id_i64]))
            .map_err(storage("replace item folders"))?;
        tx.prepare_cached("DELETE FROM item_tags WHERE item_id = ?1")
            .and_then(|mut s| s.execute([item_id_i64]))
            .map_err(storage("replace item tags"))?;
    }

    if !item.folders.is_empty() {
        let mut ins_folder = tx
            .prepare_cached(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?3)",
            )
            .map_err(storage("prepare item folder link"))?;
        let mut seen_folders = HashSet::with_capacity(item.folders.len());
        for (position, folder_id) in item.folders.iter().enumerate() {
            if !seen_folders.insert(folder_id.0) {
                continue;
            }
            ins_folder
                .execute(rusqlite::params![
                    item_id_i64,
                    folder_id.0 as i64,
                    position as i64
                ])
                .map_err(storage("insert item folder link"))?;
        }
    }

    if !item.tags.is_empty() {
        let mut ins_tag = tx
            .prepare_cached(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .map_err(storage("prepare item tag link"))?;
        let mut seen_tags = HashSet::with_capacity(item.tags.len());
        for assignment in &item.tags {
            if !seen_tags.insert(assignment.tag_id.0) {
                continue;
            }
            ins_tag
                .execute(rusqlite::params![
                    item_id_i64,
                    assignment.tag_id.0 as i64,
                    assignment.suggested as i64,
                    assignment.provenance.source,
                    assignment.provenance.updated_at_ms,
                    assignment.provenance.confidence_bps.map(|c| c as i64),
                ])
                .map_err(storage("insert item tag link"))?;
        }
    }

    let replace_palettes = if overwrite {
        !palettes_match_stored(tx, item_id_i64, &item.palettes)?
    } else {
        !item.palettes.is_empty()
    };
    if replace_palettes {
        if overwrite {
            tx.prepare_cached("DELETE FROM item_palettes WHERE item_id = ?1")
                .and_then(|mut s| s.execute([item_id_i64]))
                .map_err(storage("replace item palettes"))?;
        }
        if !item.palettes.is_empty() {
            let mut ins_palette = tx
                .prepare_cached(
                    "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(storage("prepare item palette"))?;
            for (rank, palette) in item.palettes.iter().enumerate() {
                ins_palette
                    .execute(rusqlite::params![
                        item_id_i64,
                        rank as i64,
                        palette.r as i64,
                        palette.g as i64,
                        palette.b as i64,
                        palette.ratio as f64,
                        palette.oklab_bin as i64,
                    ])
                    .map_err(storage("insert item palette"))?;
            }
        }
    }

    Ok(())
}

fn palettes_match_stored(
    tx: &Transaction<'_>,
    item_id: i64,
    incoming: &[ColorSwatch],
) -> Result<bool> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT rank, r, g, b, ratio, oklab_bin
             FROM item_palettes WHERE item_id = ?1 ORDER BY rank ASC",
        )
        .map_err(storage("prepare palette comparison"))?;
    let mut rows = stmt
        .query([item_id])
        .map_err(storage("read stored palettes"))?;
    let mut idx = 0usize;
    while let Some(row) = rows.next().map_err(storage("step stored palettes"))? {
        let Some(p) = incoming.get(idx) else {
            return Ok(false);
        };
        let rank: i64 = row.get(0).map_err(storage("palette rank"))?;
        let r: i64 = row.get(1).map_err(storage("palette r"))?;
        let g: i64 = row.get(2).map_err(storage("palette g"))?;
        let b: i64 = row.get(3).map_err(storage("palette b"))?;
        let ratio: f64 = row.get(4).map_err(storage("palette ratio"))?;
        let bin: i64 = row.get(5).map_err(storage("palette bin"))?;
        if rank != idx as i64
            || r != p.r as i64
            || g != p.g as i64
            || b != p.b as i64
            || (ratio - f64::from(p.ratio)).abs() > 1e-6
            || bin != p.oklab_bin as i64
        {
            return Ok(false);
        }
        idx += 1;
    }
    Ok(idx == incoming.len())
}

fn item_assignments(conn: &rusqlite::Connection, id: ItemId) -> Result<Vec<TagAssignment>> {
    let mut tag_stmt = conn
        .prepare_cached(
            "SELECT tag_id, suggested, source, updated_at_ms, confidence_bps
                     FROM item_tags WHERE item_id = ?1 ORDER BY tag_id",
        )
        .map_err(storage("get item tags"))?;
    tag_stmt
        .query_map([id.0 as i64], |row| {
            Ok(TagAssignment {
                tag_id: TagId(row.get(0)?),
                suggested: row.get(1)?,
                provenance: Provenance {
                    source: row.get(2)?,
                    updated_at_ms: row.get(3)?,
                    confidence_bps: row.get(4)?,
                },
            })
        })
        .map_err(storage("get item tags"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage("get item tags"))
}

/// Resolves assigned tag names for `tags_text` (indexed by `items_fts` trigram triggers),
/// failing with a clear error when the item references a tag that does not exist yet.
fn item_tags_text(tx: &Transaction<'_>, item: &Item) -> Result<String> {
    item_tags_text_cached(tx, item, None)
}

fn item_tags_text_cached(
    tx: &Transaction<'_>,
    item: &Item,
    mut cache: Option<&mut HashMap<u32, String>>,
) -> Result<String> {
    if item.tags.is_empty() {
        return Ok(String::new());
    }
    let mut stmt = tx
        .prepare_cached("SELECT name FROM tags WHERE id = ?1")
        .map_err(storage("prepare tag name lookup"))?;
    let mut names = Vec::with_capacity(item.tags.len());
    let mut seen = HashSet::with_capacity(item.tags.len());
    for assignment in &item.tags {
        if !seen.insert(assignment.tag_id.0) {
            continue;
        }
        if let Some(map) = cache.as_deref()
            && let Some(cached_name) = map.get(&assignment.tag_id.0)
        {
            names.push(cached_name.clone());
            continue;
        }
        let name: Option<String> = stmt
            .query_row([assignment.tag_id.0 as i64], |row| row.get(0))
            .optional()
            .map_err(storage("resolve tag name"))?;
        let name = name.ok_or_else(|| {
            PhoenixError::InvalidInput(format!(
                "upsert item {} references unknown tag id {}",
                item.id.0, assignment.tag_id.0
            ))
        })?;
        if let Some(map) = cache.as_deref_mut() {
            map.insert(assignment.tag_id.0, name.clone());
        }
        names.push(name);
    }
    Ok(names.join(" "))
}

/// The few item columns needed to locate an item's files on disk (thumbnail/original serving),
/// without hydrating folders, tags, palettes or the remaining item columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemMedia {
    pub id: ItemId,
    pub eagle_id: String,
    pub name: String,
    pub ext: String,
    pub kind: MediaKind,
}

impl From<&Item> for ItemMedia {
    fn from(item: &Item) -> Self {
        Self {
            id: item.id,
            eagle_id: item.eagle_id.0.clone(),
            name: item.name.clone(),
            ext: item.ext.clone(),
            kind: item.kind,
        }
    }
}

/// An [`ItemMedia`] row plus one `schema_meta` value read in the same statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemMediaLookup {
    pub media: ItemMedia,
    pub meta_value: Option<String>,
}

/// One statement: Eagle-id match first, numeric-id match second, plus one `schema_meta` value.
const ITEM_MEDIA_SQL: &str = "SELECT m.id, m.eagle_id, m.name, m.ext, m.kind,
        (SELECT value FROM schema_meta WHERE key = ?3)
     FROM (
         SELECT 0 AS rank, id, eagle_id, name, ext, kind FROM items WHERE eagle_id = ?1
         UNION ALL
         SELECT 1 AS rank, id, eagle_id, name, ext, kind FROM items WHERE id = ?2
     ) AS m
     ORDER BY m.rank
     LIMIT 1";

/// Projected item row returned for virtualized grid windows (`FetchWindow`), omitting
/// columns and relations (`item_tags`, annotations, hashes, Eagle JSON) that summaries discard.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemSummaryRow {
    pub id: ItemId,
    pub name: String,
    pub ext: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub duration_ms: Option<u64>,
    pub created_at_ms: i64,
    pub rating: u8,
    pub content_rating: ContentRating,
    pub favourite: bool,
    pub seen: bool,
    pub folders: Vec<FolderId>,
    pub thumbhash: Option<Vec<u8>>,
    pub palettes: Vec<ColorSwatch>,
}

/// Minimal item columns needed by `FetchThumbs` without loading item relations or unused fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemThumbMeta {
    pub id: ItemId,
    pub width: u32,
    pub height: u32,
    pub thumbhash: Option<Vec<u8>>,
}

// Keep the single-item and batch projections in sync with full_item_row.
macro_rules! full_item_sql {
    ($predicate:literal) => {
        concat!(
            "SELECT id, eagle_id, name, ext, kind, size_bytes, width, height, duration_ms,
                    created_at_ms, modified_at_ms, rating, content_rating, favourite, seen,
                    trashed_at_ms, url, annotation, tags_text, blake3_hash, phash, thumbhash,
                    eagle_extra_json
             FROM items WHERE id ",
            $predicate
        )
    };
}

fn full_item_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    let blake3_hash: Option<Vec<u8>> = row.get(19)?;
    let phash: Option<i64> = row.get(20)?;
    Ok(Item {
        id: ItemId(row.get(0)?),
        eagle_id: EagleId(row.get(1)?),
        name: row.get(2)?,
        ext: row.get(3)?,
        kind: MediaKind::from_str_or_other(&row.get::<_, String>(4)?),
        size_bytes: row.get(5)?,
        width: row.get(6)?,
        height: row.get(7)?,
        duration_ms: row.get::<_, Option<i64>>(8)?.map(|v| v as u64),
        created_at_ms: row.get(9)?,
        modified_at_ms: row.get(10)?,
        rating: row.get(11)?,
        content_rating: ContentRating::from_str_or_unrated(&row.get::<_, String>(12)?),
        favourite: row.get(13)?,
        seen: row.get(14)?,
        trashed_at_ms: row.get(15)?,
        url: row.get(16)?,
        annotation: row.get(17)?,
        blake3_hash: blake3_hash.and_then(|v| <[u8; 32]>::try_from(v).ok()),
        phash: phash.map(|p| p as u64),
        thumbhash: row.get(21)?,
        folders: Vec::new(),
        tags: Vec::new(),
        palettes: Vec::new(),
        eagle_extra_json: row.get(22)?,
    })
}

const FULL_ITEMS_SQL: &str = full_item_sql!("IN (SELECT value FROM json_each(?1))");
const FULL_ITEM_TAGS_SQL: &str =
    "SELECT item_id, tag_id, suggested, source, updated_at_ms, confidence_bps
     FROM item_tags WHERE item_id IN (SELECT value FROM json_each(?1))
     ORDER BY item_id, tag_id";

const ITEM_SUMMARIES_SQL: &str =
    "SELECT id, name, ext, kind, size_bytes, width, height, duration_ms,
        created_at_ms, rating, content_rating, favourite, seen, thumbhash
     FROM items
     WHERE id IN (SELECT value FROM json_each(?1))";

const ITEM_SUMMARIES_FOLDERS_SQL: &str = "SELECT item_id, folder_id
     FROM item_folders
     WHERE item_id IN (SELECT value FROM json_each(?1))
     ORDER BY item_id, position, folder_id";

const ITEM_SUMMARIES_PALETTES_SQL: &str = "SELECT item_id, r, g, b, ratio, oklab_bin
     FROM item_palettes
     WHERE item_id IN (SELECT value FROM json_each(?1))
     ORDER BY item_id, rank";

const ITEM_THUMB_META_WITH_HASH_SQL: &str = "SELECT id, width, height, thumbhash
     FROM items
     WHERE id IN (SELECT value FROM json_each(?1))";

const ITEM_THUMB_META_SQL: &str = "SELECT id, width, height
     FROM items
     WHERE id IN (SELECT value FROM json_each(?1))";

fn dedup_item_ids_json(ids: &[ItemId]) -> Result<(String, usize)> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut unique = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id.0) {
            unique.push(id.0);
        }
    }
    let json = serde_json::to_string(&unique)
        .map_err(|e| PhoenixError::Storage(format!("encode item id batch: {e}")))?;
    Ok((json, unique.len()))
}

impl PhoenixDb {
    /// Resolves `raw` (an Eagle id, else a dense numeric id) to the item's file-locating columns
    /// and reads `schema_meta[meta_key]` alongside, all in one indexed statement.
    ///
    /// An Eagle id match wins over a numeric id match, like `resolve_item_id` in `phoenixd`, so
    /// an all-digit Eagle id is never shadowed by another item's numeric id.
    pub fn lookup_item_media(&self, raw: &str, meta_key: &str) -> Result<Option<ItemMediaLookup>> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        let numeric: Option<i64> = raw.parse::<u32>().ok().map(i64::from);
        self.conn()
            .prepare_cached(ITEM_MEDIA_SQL)
            .map_err(storage("prepare item media lookup"))?
            .query_row(rusqlite::params![raw, numeric, meta_key], |row| {
                let id: i64 = row.get(0)?;
                let kind: String = row.get(4)?;
                Ok(ItemMediaLookup {
                    media: ItemMedia {
                        id: ItemId(id as u32),
                        eagle_id: row.get(1)?,
                        name: row.get(2)?,
                        ext: row.get(3)?,
                        kind: MediaKind::from_str_or_other(&kind),
                    },
                    meta_value: row.get(5)?,
                })
            })
            .optional()
            .map_err(storage("look up item media"))
    }

    /// Loads projected window summaries for `ids` in at most three batched statements inside one
    /// read-only snapshot transaction (`items`, `item_folders`, `item_palettes`), skipping
    /// `item_tags` and unused columns. Preserves the order of `ids` and skips missing rows.
    pub fn get_item_summaries(&self, ids: &[ItemId]) -> Result<Vec<ItemSummaryRow>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let (ids_json, unique_len) = dedup_item_ids_json(ids)?;
        let has_duplicates = unique_len != ids.len();
        let _tx = self.begin_read_snapshot("begin item summaries read transaction")?;

        let mut by_id: HashMap<u32, ItemSummaryRow> = HashMap::with_capacity(unique_len);
        {
            let mut stmt = self
                .conn()
                .prepare_cached(ITEM_SUMMARIES_SQL)
                .map_err(storage("prepare item summaries"))?;
            let rows = stmt
                .query_map([&ids_json], |row| {
                    let id: u32 = row.get(0)?;
                    let kind = MediaKind::from_str_or_other(row.get_ref(3)?.as_str()?);
                    let content_rating =
                        ContentRating::from_str_or_unrated(row.get_ref(10)?.as_str()?);
                    Ok(ItemSummaryRow {
                        id: ItemId(id),
                        name: row.get(1)?,
                        ext: row.get(2)?,
                        kind,
                        size_bytes: row.get(4)?,
                        width: row.get(5)?,
                        height: row.get(6)?,
                        duration_ms: row.get::<_, Option<i64>>(7)?.map(|v| v as u64),
                        created_at_ms: row.get(8)?,
                        rating: row.get(9)?,
                        content_rating,
                        favourite: row.get(11)?,
                        seen: row.get(12)?,
                        folders: Vec::new(),
                        thumbhash: row.get(13)?,
                        palettes: Vec::new(),
                    })
                })
                .map_err(storage("query item summaries"))?;
            for row in rows {
                let summary = row.map_err(storage("read item summary"))?;
                by_id.insert(summary.id.0, summary);
            }
        }

        if by_id.is_empty() {
            return Ok(Vec::new());
        }

        {
            let mut stmt = self
                .conn()
                .prepare_cached(ITEM_SUMMARIES_FOLDERS_SQL)
                .map_err(storage("prepare item summary folders"))?;
            let rows = stmt
                .query_map([&ids_json], |row| {
                    Ok((row.get::<_, u32>(0)?, FolderId(row.get::<_, u32>(1)?)))
                })
                .map_err(storage("query item summary folders"))?;
            for row in rows {
                let (item_id, folder_id) = row.map_err(storage("read item summary folder"))?;
                if let Some(summary) = by_id.get_mut(&item_id) {
                    summary.folders.push(folder_id);
                }
            }
        }

        {
            let mut stmt = self
                .conn()
                .prepare_cached(ITEM_SUMMARIES_PALETTES_SQL)
                .map_err(storage("prepare item summary palettes"))?;
            let rows = stmt
                .query_map([&ids_json], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        ColorSwatch {
                            r: row.get(1)?,
                            g: row.get(2)?,
                            b: row.get(3)?,
                            ratio: row.get::<_, f64>(4)? as f32,
                            oklab_bin: row.get(5)?,
                        },
                    ))
                })
                .map_err(storage("query item summary palettes"))?;
            for row in rows {
                let (item_id, swatch) = row.map_err(storage("read item summary palette"))?;
                if let Some(summary) = by_id.get_mut(&item_id) {
                    summary.palettes.push(swatch);
                }
            }
        }

        let mut ordered = Vec::with_capacity(ids.len());
        if has_duplicates {
            for id in ids {
                if let Some(summary) = by_id.get(&id.0) {
                    ordered.push(summary.clone());
                }
            }
        } else {
            for id in ids {
                if let Some(summary) = by_id.remove(&id.0) {
                    ordered.push(summary);
                }
            }
        }
        Ok(ordered)
    }

    /// Loads dimensions (and optional inline `thumbhash`) for `ids` in one batched statement,
    /// preserving the order of `ids` and skipping missing rows.
    pub fn get_item_thumb_meta(
        &self,
        ids: &[ItemId],
        include_thumbhash: bool,
    ) -> Result<Vec<ItemThumbMeta>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let (ids_json, unique_len) = dedup_item_ids_json(ids)?;
        let has_duplicates = unique_len != ids.len();
        let mut by_id: HashMap<u32, ItemThumbMeta> = HashMap::with_capacity(unique_len);
        if include_thumbhash {
            let mut stmt = self
                .conn()
                .prepare_cached(ITEM_THUMB_META_WITH_HASH_SQL)
                .map_err(storage("prepare item thumb meta with hash"))?;
            let rows = stmt
                .query_map([&ids_json], |row| {
                    let id: u32 = row.get(0)?;
                    Ok(ItemThumbMeta {
                        id: ItemId(id),
                        width: row.get(1)?,
                        height: row.get(2)?,
                        thumbhash: row.get(3)?,
                    })
                })
                .map_err(storage("query item thumb meta with hash"))?;
            for row in rows {
                let meta = row.map_err(storage("read item thumb meta with hash"))?;
                by_id.insert(meta.id.0, meta);
            }
        } else {
            let mut stmt = self
                .conn()
                .prepare_cached(ITEM_THUMB_META_SQL)
                .map_err(storage("prepare item thumb meta"))?;
            let rows = stmt
                .query_map([&ids_json], |row| {
                    let id: u32 = row.get(0)?;
                    Ok(ItemThumbMeta {
                        id: ItemId(id),
                        width: row.get(1)?,
                        height: row.get(2)?,
                        thumbhash: None,
                    })
                })
                .map_err(storage("query item thumb meta"))?;
            for row in rows {
                let meta = row.map_err(storage("read item thumb meta"))?;
                by_id.insert(meta.id.0, meta);
            }
        }

        let mut ordered = Vec::with_capacity(ids.len());
        if has_duplicates {
            for id in ids {
                if let Some(meta) = by_id.get(&id.0) {
                    ordered.push(meta.clone());
                }
            }
        } else {
            for id in ids {
                if let Some(meta) = by_id.remove(&id.0) {
                    ordered.push(meta);
                }
            }
        }
        Ok(ordered)
    }

    /// Read full items and their relations in four queries from one snapshot. As with
    /// get_item_summaries, retain request order and duplicates and skip missing IDs.
    pub fn get_items(&self, ids: &[ItemId]) -> Result<Vec<Item>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let (json, unique) = dedup_item_ids_json(ids)?;
        let _tx = self.begin_read_snapshot("begin full items read transaction")?;
        let mut items = HashMap::with_capacity(unique);
        let mut stmt = self
            .conn()
            .prepare_cached(FULL_ITEMS_SQL)
            .map_err(storage("prepare full items"))?;
        let rows = stmt
            .query_map([&json], full_item_row)
            .map_err(storage("query full items"))?;
        for row in rows {
            let item = row.map_err(storage("read full item"))?;
            items.insert(item.id, item);
        }

        // Each relation query starts with item_id and orders the remaining columns
        // exactly as get_item does. Separate queries avoid a cartesian product.
        let mut attach = |sql: &str,
                          add: fn(&mut Item, &rusqlite::Row<'_>) -> rusqlite::Result<()>|
         -> rusqlite::Result<()> {
            let mut stmt = self.conn().prepare_cached(sql)?;
            let mut rows = stmt.query([&json])?;
            while let Some(row) = rows.next()? {
                if let Some(item) = items.get_mut(&ItemId(row.get(0)?)) {
                    add(item, row)?;
                }
            }
            Ok(())
        };
        attach(ITEM_SUMMARIES_FOLDERS_SQL, |item, row| {
            item.folders.push(FolderId(row.get(1)?));
            Ok(())
        })
        .map_err(storage("read item folders"))?;
        attach(FULL_ITEM_TAGS_SQL, |item, row| {
            item.tags.push(TagAssignment {
                tag_id: TagId(row.get(1)?),
                suggested: row.get(2)?,
                provenance: Provenance {
                    source: row.get(3)?,
                    updated_at_ms: row.get(4)?,
                    confidence_bps: row.get(5)?,
                },
            });
            Ok(())
        })
        .map_err(storage("read item tags"))?;
        attach(ITEM_SUMMARIES_PALETTES_SQL, |item, row| {
            item.palettes.push(ColorSwatch {
                r: row.get(1)?,
                g: row.get(2)?,
                b: row.get(3)?,
                ratio: row.get::<_, f64>(4)? as f32,
                oklab_bin: row.get(5)?,
            });
            Ok(())
        })
        .map_err(storage("read item palettes"))?;

        if unique == ids.len() {
            Ok(ids.iter().filter_map(|id| items.remove(id)).collect())
        } else {
            Ok(ids.iter().filter_map(|id| items.get(id).cloned()).collect())
        }
    }

    fn get_item_with_hook(
        &self,
        id: ItemId,
        after_item_row: Option<&dyn Fn()>,
    ) -> Result<Option<Item>> {
        let _tx = self.begin_read_snapshot("begin get item read transaction")?;
        let item_row = self
            .conn()
            .query_row(full_item_sql!("= ?1"), [id.0 as i64], full_item_row)
            .optional()
            .map_err(storage("get item"))?;

        let Some(mut item) = item_row else {
            return Ok(None);
        };

        if let Some(hook) = after_item_row {
            hook();
        }

        item.folders = {
            let mut folder_stmt = self
                .conn()
                .prepare_cached(
                    "SELECT folder_id FROM item_folders
                     WHERE item_id = ?1 ORDER BY position, folder_id",
                )
                .map_err(storage("get item folders"))?;
            folder_stmt
                .query_map([id.0 as i64], |row| row.get::<_, i64>(0))
                .map_err(storage("get item folders"))?
                .map(|r| r.map(|v| FolderId(v as u32)))
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage("get item folders"))?
        };

        item.tags = item_assignments(self.conn(), id)?;

        item.palettes = {
            let mut palette_stmt = self
                .conn()
                .prepare_cached(
                    "SELECT r, g, b, ratio, oklab_bin
                     FROM item_palettes WHERE item_id = ?1 ORDER BY rank",
                )
                .map_err(storage("get item palettes"))?;
            palette_stmt
                .query_map([id.0 as i64], |row| {
                    Ok(ColorSwatch {
                        r: row.get(0)?,
                        g: row.get(1)?,
                        b: row.get(2)?,
                        ratio: row.get::<_, f64>(3)? as f32,
                        oklab_bin: row.get(4)?,
                    })
                })
                .map_err(storage("get item palettes"))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage("get item palettes"))?
        };

        Ok(Some(item))
    }
}

impl ItemRepository for PhoenixDb {
    fn get_item(&self, id: ItemId) -> Result<Option<Item>> {
        self.get_item_with_hook(id, None)
    }

    fn upsert_items_batch(&mut self, items: &[Item]) -> Result<usize> {
        let mut tag_cache = HashMap::new();
        for chunk in items.chunks(BATCH_CHUNK_SIZE) {
            let tx = self
                .conn_mut()
                .transaction()
                .map_err(storage("begin upsert transaction"))?;
            for item in chunk {
                write_item_cached(&tx, item, true, Some(&mut tag_cache))?;
            }
            tx.commit().map_err(storage("commit upsert transaction"))?;
        }
        Ok(items.len())
    }

    fn count_items(&self, include_trashed: bool) -> Result<u64> {
        let count: i64 = if include_trashed {
            self.conn()
                .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
                .map_err(|e| PhoenixError::Storage(format!("count items: {e}")))?
        } else {
            // Subtracting the tiny partial covering index `idx_items_trashed` from the smallest
            // full covering index on `items` avoids scanning the multi-GB `items` table or wider
            // active sort indexes while remaining a single atomic statement.
            self.conn()
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM items) - \
                            (SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NOT NULL)",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| PhoenixError::Storage(format!("count active items: {e}")))?
        };
        Ok(count.max(0) as u64)
    }

    fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<ItemId>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit as i64;

        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let (fts_tokens, short_tokens): (Vec<&str>, Vec<&str>) =
            tokens.into_iter().partition(|t| t.chars().count() >= 3);

        // The trigram tokenizer refuses tokens under 3 codepoints:
        // - all tokens < 3 chars: LIKE fallback across every FTS-indexed column + item_ocr.
        // - >= 1 token with >= 3 chars: match each unique long token across `items_fts UNION
        //   item_ocr_fts` inside a materialized `fts_hits` CTE, force `fts_hits -> items` join
        //   order via `CROSS JOIN` + `+i.trashed_at_ms IS NULL` (preventing quadratic plans when
        //   `sqlite_stat1` is absent), and apply short-token LIKE post-filters only to candidates.
        let ids = if fts_tokens.is_empty() {
            let patterns: Vec<String> = short_tokens
                .iter()
                .map(|t| crate::search::like_pattern(t))
                .collect();
            let mut params: Vec<&dyn rusqlite::ToSql> =
                patterns.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
            params.push(&limit);
            let where_clause = (1..=patterns.len())
                .map(|i| {
                    format!(
                        "(name LIKE ?{i} ESCAPE '\\' OR annotation LIKE ?{i} ESCAPE '\\' OR url LIKE ?{i} ESCAPE '\\' OR tags_text LIKE ?{i} ESCAPE '\\' OR id IN ({}))",
                        crate::ocr::search_subquery(i, true)
                    )
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            let sql = format!(
                "SELECT id FROM items WHERE trashed_at_ms IS NULL AND {where_clause} ORDER BY id LIMIT ?{}",
                patterns.len() + 1
            );
            let mut stmt = self
                .conn()
                .prepare_cached(&sql)
                .map_err(storage("prepare fts fallback search"))?;
            stmt.query_map(rusqlite::params_from_iter(params), |row| {
                row.get::<_, i64>(0)
            })
            .map_err(storage("run fts fallback search"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage("run fts fallback search"))?
        } else {
            let mut seen_fts = HashSet::with_capacity(fts_tokens.len());
            let fts_phrases: Vec<String> = fts_tokens
                .iter()
                .filter(|t| seen_fts.insert(t.to_lowercase()))
                .map(|t| crate::search::fts_phrase(t))
                .collect();
            let mut seen_short = HashSet::with_capacity(short_tokens.len());
            let patterns: Vec<String> = short_tokens
                .iter()
                .filter(|t| seen_short.insert(t.to_lowercase()))
                .map(|t| crate::search::like_pattern(t))
                .collect();
            let sql = build_items_fts_sql(fts_phrases.len(), patterns.len());
            let mut params: Vec<&dyn rusqlite::ToSql> =
                Vec::with_capacity(fts_phrases.len() + patterns.len() + 1);
            for phrase in &fts_phrases {
                params.push(phrase);
            }
            for p in &patterns {
                params.push(p);
            }
            params.push(&limit);
            let mut stmt = self
                .conn()
                .prepare_cached(&sql)
                .map_err(storage("prepare fts search"))?;
            stmt.query_map(rusqlite::params_from_iter(params), |row| {
                row.get::<_, i64>(0)
            })
            .map_err(storage("run fts search"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage("run fts search"))?
        };

        Ok(ids.into_iter().map(|v| ItemId(v as u32)).collect())
    }

    fn purge_expired_trash(&mut self, cutoff_ms: i64) -> Result<u64> {
        let deleted = self
            .conn_mut()
            .execute(
                &format!(
                    "DELETE FROM items WHERE trashed_at_ms IS NOT NULL AND trashed_at_ms <= ?1
                     AND {PURGEABLE_TRASH_SQL}"
                ),
                [cutoff_ms],
            )
            .map_err(storage("purge expired trash"))?;
        Ok(deleted as u64)
    }
}

/// Builds the FTS5 (and optional short-token LIKE post-filter) SQL for `search_fts`.
///
/// Each long token (`?1..=?fts_count`) is matched across `items_fts UNION ALL item_ocr_fts`
/// individually so multi-word queries spanning title/metadata and OCR text match cleanly.
/// `CROSS JOIN items i` + `+i.trashed_at_ms IS NULL` guarantees SQLite probes `items` by
/// `INTEGER PRIMARY KEY` from the materialized `fts_hits` even without `sqlite_stat1`.
fn build_items_fts_sql(fts_count: usize, short_count: usize) -> String {
    debug_assert!(fts_count >= 1);
    let fts_cte = if fts_count == 1 {
        "SELECT id, MIN(rank) AS rank FROM (
             SELECT f.rowid AS id, f.rank AS rank FROM items_fts f
             WHERE items_fts MATCH ?1
             UNION ALL
             SELECT o.rowid AS id, o.rank AS rank FROM item_ocr_fts o
             WHERE item_ocr_fts MATCH ?1
         )
         GROUP BY id"
            .to_string()
    } else {
        let per_token = (1..=fts_count)
            .map(|p| {
                format!(
                    "SELECT id, MIN(rank) AS rank FROM (
                         SELECT f.rowid AS id, f.rank AS rank FROM items_fts f
                         WHERE items_fts MATCH ?{p}
                         UNION ALL
                         SELECT o.rowid AS id, o.rank AS rank FROM item_ocr_fts o
                         WHERE item_ocr_fts MATCH ?{p}
                     )
                     GROUP BY id"
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        format!(
            "SELECT id, SUM(rank) AS rank FROM ({per_token})
             GROUP BY id
             HAVING COUNT(*) = {fts_count}"
        )
    };
    let like_clause = if short_count == 0 {
        String::new()
    } else {
        let filters = (0..short_count)
            .map(|idx| {
                let p = fts_count + idx + 1;
                format!(
                    "(i.name LIKE ?{p} ESCAPE '\\' OR i.annotation LIKE ?{p} ESCAPE '\\' OR i.url LIKE ?{p} ESCAPE '\\' OR i.tags_text LIKE ?{p} ESCAPE '\\' OR EXISTS (SELECT 1 FROM item_ocr o WHERE o.item_id = i.id AND o.has_text = 1 AND o.ocr_text LIKE ?{p} ESCAPE '\\'))"
                )
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        format!(" AND {filters}")
    };
    let limit_param = fts_count + short_count + 1;
    format!(
        "WITH fts_hits AS MATERIALIZED ({fts_cte})
         SELECT i.id
         FROM fts_hits h
         CROSS JOIN items i ON i.id = h.id
         WHERE +i.trashed_at_ms IS NULL{like_clause}
         ORDER BY h.rank, i.id
         LIMIT ?{limit_param}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_item_media_resolves_eagle_then_numeric_id_with_meta() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        let mut video = base_item(1, "clip");
        video.ext = "mp4".into();
        video.kind = MediaKind::Video;
        let mut digits = base_item(2, "digits");
        // An all-digit Eagle id that collides with item 1's numeric id must win.
        digits.eagle_id = EagleId("1".into());
        db.upsert_items_batch(&[video, digits]).expect("upsert");
        db.conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES ('library_root', '/lib')",
                [],
            )
            .expect("meta");

        let by_eagle = db
            .lookup_item_media(" EAGLE00000001 ", "library_root")
            .expect("lookup")
            .expect("found");
        assert_eq!(
            by_eagle.media,
            ItemMedia {
                id: ItemId(1),
                eagle_id: "EAGLE00000001".into(),
                name: "clip".into(),
                ext: "mp4".into(),
                kind: MediaKind::Video,
            }
        );
        assert_eq!(by_eagle.meta_value.as_deref(), Some("/lib"));

        let shadowed = db.lookup_item_media("1", "library_root").unwrap().unwrap();
        assert_eq!(shadowed.media.id, ItemId(2), "eagle id beats numeric id");
        let numeric = db.lookup_item_media("2", "missing_key").unwrap().unwrap();
        assert_eq!(numeric.media.name, "digits");
        assert_eq!(numeric.meta_value, None);

        assert!(db.lookup_item_media("", "library_root").unwrap().is_none());
        assert!(
            db.lookup_item_media("nope", "library_root")
                .unwrap()
                .is_none()
        );
        assert!(
            db.lookup_item_media("99", "library_root")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn lookup_item_media_uses_indexes_not_table_scans() {
        let db = PhoenixDb::open_in_memory().expect("db");
        let mut statement = db
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {ITEM_MEDIA_SQL}"))
            .expect("plan");
        let details: Vec<String> = statement
            .query_map(rusqlite::params!["x", 1i64, "library_root"], |row| {
                row.get::<_, String>(3)
            })
            .expect("rows")
            .collect::<std::result::Result<_, _>>()
            .expect("collect");
        let scans: Vec<&String> = details
            .iter()
            .filter(|d| d.starts_with("SCAN items") || d.starts_with("SCAN schema_meta"))
            .collect();
        assert!(scans.is_empty(), "unexpected table scan: {details:?}");
    }

    fn base_item(id: u32, name: &str) -> Item {
        Item {
            id: ItemId(id),
            eagle_id: EagleId(format!("EAGLE{id:08}")),
            name: name.to_string(),
            ext: "jpg".to_string(),
            kind: MediaKind::Image,
            size_bytes: 1024,
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 1_000_000,
            modified_at_ms: 1_000_000,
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
        }
    }

    fn provenance(source: &str) -> Provenance {
        Provenance {
            source: source.to_string(),
            updated_at_ms: 1_700_000_000_000,
            confidence_bps: None,
        }
    }

    fn sorted_search(db: &PhoenixDb, query: &str, limit: usize) -> Vec<ItemId> {
        let mut ids = db.search_fts(query, limit).expect("search");
        ids.sort();
        ids
    }

    fn seed_tag(db: &PhoenixDb, id: u32, name: &str) {
        db.conn()
            .execute(
                "INSERT INTO tags (id, name) VALUES (?1, ?2)",
                rusqlite::params![id as i64, name],
            )
            .expect("seed tag");
    }

    fn seed_folder(db: &PhoenixDb, id: u32, name: &str) {
        db.conn()
            .execute(
                "INSERT INTO folders (id, name) VALUES (?1, ?2)",
                rusqlite::params![id as i64, name],
            )
            .expect("seed folder");
    }

    #[test]
    fn seen_and_favourite_edits_keep_filing_and_do_not_queue_an_outgoing_sync() {
        let mut db = PhoenixDb::open_in_memory().unwrap();
        seed_tag(&db, 1, "sunlight");
        seed_folder(&db, 3, "trips");
        let mut item = base_item(5, "mountain");
        item.folders.push(FolderId(3));
        item.tags.push(TagAssignment {
            tag_id: TagId(1),
            suggested: false,
            provenance: provenance("human"),
        });
        db.upsert_items_batch(std::slice::from_ref(&item)).unwrap();
        db.conn()
            .execute_batch(
                "DELETE FROM eagle_dirty;
             UPDATE item_folders SET position=74 WHERE item_id=5;
             CREATE TRIGGER forbid_tag_delete BEFORE DELETE ON item_tags
                BEGIN SELECT RAISE(ABORT,'unexpected assignment deletion'); END;",
            )
            .unwrap();
        item.seen = true;
        item.favourite = true;
        item.modified_at_ms += 50;
        let tx = db.conn_mut().transaction().unwrap();
        update_metadata_in_tx(&tx, &item, &item.tags).unwrap();
        tx.commit().unwrap();
        let dirty: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM eagle_dirty", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dirty, 0);
        let pos: i64 = db
            .conn()
            .query_row(
                "SELECT position FROM item_folders WHERE item_id=5",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pos, 74);
        assert_eq!(db.get_item(item.id).unwrap(), Some(item));
    }

    #[test]
    fn upsert_get_item_round_trip_preserves_folders_tags_and_palettes() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        seed_folder(&db, 1, "references");
        seed_folder(&db, 2, "sub");
        seed_tag(&db, 1, "maid");
        seed_tag(&db, 2, "cosplay");

        let mut item = base_item(7, "白猫メイド");
        item.ext = ".PNG".to_string();
        item.rating = 7;
        item.content_rating = ContentRating::Explicit;
        item.favourite = true;
        item.seen = true;
        item.duration_ms = Some(15_000);
        item.url = Some("https://example.com/1.png".to_string());
        item.annotation = Some("café au lait".to_string());
        item.folders = vec![FolderId(1), FolderId(2)];
        item.tags = vec![
            TagAssignment {
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("eagle-import"),
            },
            TagAssignment {
                tag_id: TagId(2),
                suggested: true,
                provenance: Provenance {
                    source: "ai:auto-tagger".to_string(),
                    updated_at_ms: 1_700_000_001_000,
                    confidence_bps: Some(9_500),
                },
            },
        ];
        item.palettes = vec![
            ColorSwatch {
                r: 10,
                g: 20,
                b: 30,
                ratio: 0.5,
                oklab_bin: 7,
            },
            ColorSwatch {
                r: 200,
                g: 150,
                b: 100,
                ratio: 0.25,
                oklab_bin: 61,
            },
        ];
        item.blake3_hash = Some([0xAB; 32]);
        item.phash = Some(12_345_678_901_234_567);
        item.thumbhash = Some(vec![1, 2, 3, 250]);
        item.eagle_extra_json =
            Some(r#"{"customEagleField": {"name": "model", "value": "portrait"}}"#.to_string());

        assert_eq!(db.upsert_items_batch(&[item.clone()]).expect("upsert"), 1);

        let got = db
            .get_item(ItemId(7))
            .expect("get item")
            .expect("item exists");
        let mut expected = item.clone();
        expected.ext = "png".to_string();
        expected.rating = 5;
        assert_eq!(got, expected);
        assert_eq!(got.folders, vec![FolderId(1), FolderId(2)]);

        let other = base_item(3, "other");
        db.upsert_items_batch(std::slice::from_ref(&other)).unwrap();
        assert!(db.get_items(&[]).unwrap().is_empty());
        assert_eq!(
            db.get_items(&[item.id, ItemId(404), other.id, item.id])
                .unwrap(),
            [got.clone(), other, got]
        );

        let tags_text: String = db
            .conn()
            .query_row("SELECT tags_text FROM items WHERE id = 7", [], |row| {
                row.get(0)
            })
            .expect("read tags_text");
        assert_eq!(tags_text, "maid cosplay");

        // Re-upserting with fewer relations replaces the stale join rows.
        let mut slim = item.clone();
        slim.name = "renamed".to_string();
        slim.folders.clear();
        slim.tags.clear();
        slim.palettes.clear();
        assert_eq!(
            db.upsert_items_batch(&[slim.clone()]).expect("re-upsert"),
            1
        );
        let updated = db
            .get_item(ItemId(7))
            .expect("get updated")
            .expect("still exists");
        let mut expected_slim = slim.clone();
        expected_slim.ext = "png".to_string();
        expected_slim.rating = 5;
        assert_eq!(updated, expected_slim);
        assert!(updated.folders.is_empty());
        assert!(updated.tags.is_empty());
        assert!(updated.palettes.is_empty());

        assert!(db.get_item(ItemId(999)).expect("get missing").is_none());
    }

    #[test]
    fn upsert_rejects_unknown_tag_with_clear_error() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let mut item = base_item(1, "tagged");

        item.tags = vec![TagAssignment {
            tag_id: TagId(99),
            suggested: false,
            provenance: provenance("user"),
        }];
        let err = db
            .upsert_items_batch(&[item])
            .expect_err("unknown tag must fail");
        match err {
            PhoenixError::InvalidInput(msg) => assert!(msg.contains("99"), "msg: {msg}"),
            other => panic!("expected InvalidInput, got {other:?}"),
        }
        assert!(db.get_item(ItemId(1)).expect("get").is_none());
    }

    #[test]
    fn upsert_batch_2000_items_is_counted_and_retrievable() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let items: Vec<Item> = (0..2000)
            .map(|i| base_item(i, &format!("batch item {i}")))
            .collect();

        assert_eq!(db.upsert_items_batch(&items).expect("upsert"), 2000);
        assert_eq!(db.count_items(true).expect("count all"), 2000);
        assert!(db.get_item(ItemId(1999)).expect("get last").is_some());
    }

    #[test]
    fn upsert_batch_spans_transaction_chunk_boundary() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let total = BATCH_CHUNK_SIZE + 1;
        let items: Vec<Item> = (0..total)
            .map(|i| base_item(i as u32, &format!("chunk {i}")))
            .collect();

        assert_eq!(db.upsert_items_batch(&items).expect("upsert"), total);
        assert_eq!(db.count_items(true).expect("count all"), total as u64);
        assert!(
            db.get_item(ItemId(total as u32 - 1))
                .expect("get last")
                .is_some()
        );
    }

    #[test]
    fn fts_search_latin_cjk_and_short_query_fallback() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        seed_tag(&db, 1, "maid");
        seed_tag(&db, 2, "cosplay");

        let mut jp = base_item(1, "白猫メイド 立ち絵 portrait");
        jp.annotation = Some("cosplay maid café".to_string());
        jp.tags = vec![
            TagAssignment {
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("user"),
            },
            TagAssignment {
                tag_id: TagId(2),
                suggested: false,
                provenance: provenance("user"),
            },
        ];

        let mut tags_only = base_item(2, "another portrait");
        tags_only.annotation = Some("x".to_string());
        tags_only.tags = vec![TagAssignment {
            tag_id: TagId(2),
            suggested: true,
            provenance: provenance("ai:auto-tagger"),
        }];

        let mut trashed = base_item(3, "landscape mountains");
        trashed.trashed_at_ms = Some(1_000_000);

        let mut url_item = base_item(4, "untitled");
        url_item.url = Some("https://example.jp".to_string());

        db.upsert_items_batch(&[jp, tags_only, trashed, url_item])
            .expect("upsert");

        // FTS5 trigram path (every token >= 3 codepoints), Latin + CJK.
        assert_eq!(
            db.search_fts("白猫メ", 10).expect("fts cjk"),
            vec![ItemId(1)]
        );
        assert_eq!(
            db.search_fts("メイド", 10).expect("fts cjk"),
            vec![ItemId(1)]
        );
        assert_eq!(
            sorted_search(&db, "portrait", 10),
            vec![ItemId(1), ItemId(2)]
        );
        assert_eq!(db.search_fts("portrait", 1).expect("fts limit").len(), 1);
        // Tags live in tags_text so FTS finds items by tag too.
        assert_eq!(
            sorted_search(&db, "cosplay", 10),
            vec![ItemId(1), ItemId(2)]
        );
        assert_eq!(db.search_fts("maid", 10).expect("fts tag"), vec![ItemId(1)]);

        // Short queries (< 3 codepoints) fall back to LIKE on the same columns.
        assert_eq!(
            db.search_fts("白猫", 10).expect("like cjk"),
            vec![ItemId(1)]
        );
        assert_eq!(db.search_fts("メ", 10).expect("like cjk"), vec![ItemId(1)]);
        assert_eq!(sorted_search(&db, "port", 10), vec![ItemId(1), ItemId(2)]);

        // Short multi-token queries keep token-wise AND semantics, across any field.
        assert_eq!(
            db.search_fts("白猫 portrait", 10)
                .expect("like multi-token"),
            vec![ItemId(1)]
        );
        assert_eq!(
            db.search_fts("白猫 café", 10).expect("like cross-field"),
            vec![ItemId(1)]
        );

        // Both search paths cover the indexed url column.
        assert_eq!(db.search_fts("jp", 10).expect("like url"), vec![ItemId(4)]);
        assert_eq!(
            db.search_fts("example.jp", 10).expect("fts url"),
            vec![ItemId(4)]
        );

        // Trashed items are excluded from both search paths.
        assert!(
            db.search_fts("landscape", 10)
                .expect("fts trashed")
                .is_empty()
        );
        assert!(db.search_fts("land", 10).expect("like trashed").is_empty());

        // Empty and whitespace-only queries never error and return nothing.
        assert!(db.search_fts("", 10).expect("empty query").is_empty());
        assert!(db.search_fts("   ", 10).expect("blank query").is_empty());
    }

    #[test]
    fn fts_search_special_characters_are_sanitized() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");

        let mut quoted = base_item(1, "snow \"glass\" castle");
        let mut star = base_item(2, "star * mineral gem");
        let colon = base_item(3, "red:blue gradient");
        let dash = base_item(4, "star-dash - mix");
        quoted.annotation = Some("annotation with \"quotes\"".to_string());
        star.annotation = Some("percent % sign".to_string());
        db.upsert_items_batch(&[quoted, star, colon, dash])
            .expect("upsert");

        // Double-quoted phrase: embedded quotes doubled, `*`/`-`/`:` are literals.
        assert_eq!(
            db.search_fts("\"glass\"", 10).expect("quoted"),
            vec![ItemId(1)]
        );
        assert_eq!(
            db.search_fts("red:blue", 10).expect("colon"),
            vec![ItemId(3)]
        );
        assert_eq!(
            db.search_fts("star-dash", 10).expect("dash"),
            vec![ItemId(4)]
        );

        // One- and two-character operator queries never error (LIKE fallback).
        assert_eq!(db.search_fts("*", 10).expect("star"), vec![ItemId(2)]);
        assert_eq!(db.search_fts("-", 10).expect("dash"), vec![ItemId(4)]);
        assert_eq!(db.search_fts(":", 10).expect("colon"), vec![ItemId(3)]);
        assert_eq!(db.search_fts("\"", 10).expect("quote"), vec![ItemId(1)]);

        // Multi-token queries mixing operators fall back to LIKE without error.
        assert_eq!(
            db.search_fts("star *", 10).expect("star phrase"),
            vec![ItemId(2)]
        );
        assert_eq!(
            db.search_fts("dash -", 10).expect("dash phrase"),
            vec![ItemId(4)]
        );

        // LIKE wildcards are escaped: a bare `%` only matches items literally containing it.
        assert_eq!(
            db.search_fts("%", 10).expect("percent like"),
            vec![ItemId(2)]
        );
        assert!(db.search_fts("_", 10).expect("underscore like").is_empty());

        // Pure-operator FTS queries (>= 3 chars) are quoted literals, not syntax errors.
        assert!(
            db.search_fts("\"\"\"", 10)
                .expect("triple quote")
                .is_empty()
        );
        assert!(
            db.search_fts("*:*", 10)
                .expect("star colon star")
                .is_empty()
        );
        assert!(db.search_fts("#-*", 10).expect("garbage").is_empty());
    }

    #[test]
    fn purge_expired_trash_removes_items_past_cutoff() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let now_ms: i64 = 1_700_000_000_000;
        let day_ms: i64 = 86_400_000;
        let cutoff = now_ms - 30 * day_ms;

        let mut old = base_item(1, "old trash");
        old.trashed_at_ms = Some(now_ms - 40 * day_ms);
        let mut recent = base_item(2, "recent trash");
        recent.trashed_at_ms = Some(now_ms - 10 * day_ms);
        let live = base_item(3, "live item");
        db.upsert_items_batch(&[old, recent, live]).expect("upsert");

        // Give the purged item join rows to prove cascades clean them up.
        seed_folder(&db, 1, "junk");
        seed_tag(&db, 1, "junk");
        db.conn()
            .execute(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, 0)",
                rusqlite::params![1, 1],
            )
            .expect("seed item folder");
        db.conn()
            .execute(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 VALUES (?1, ?2, 0, 'user', 1)",
                rusqlite::params![1, 1],
            )
            .expect("seed item tag");
        db.conn()
            .execute(
                "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                 VALUES (?1, 0, 1, 2, 3, 0.5, 4)",
                [1],
            )
            .expect("seed item palette");

        assert_eq!(db.purge_expired_trash(cutoff).expect("purge"), 1);
        assert_eq!(db.count_items(true).expect("count all"), 2);
        assert_eq!(db.count_items(false).expect("count live"), 1);

        assert!(db.get_item(ItemId(1)).expect("purged gone").is_none());
        assert!(db.get_item(ItemId(2)).expect("recent kept").is_some());
        assert!(db.get_item(ItemId(3)).expect("live kept").is_some());

        // FTS entries and join rows cascade away with the deleted item.
        assert!(
            db.search_fts("old trash", 10)
                .expect("fts purged")
                .is_empty()
        );
        let joins: i64 = db
            .conn()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM item_folders)
                      + (SELECT COUNT(*) FROM item_tags)
                      + (SELECT COUNT(*) FROM item_palettes)",
                [],
                |row| row.get(0),
            )
            .expect("join counts");
        assert_eq!(joins, 0);

        // Purging again is a no-op.
        assert_eq!(db.purge_expired_trash(cutoff).expect("purge again"), 0);
    }

    #[test]
    fn insert_new_item_never_overwrites_a_colliding_id_or_eagle_id() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        db.upsert_items_batch(&[base_item(7, "original")]).unwrap();

        let tx = db.conn_mut().transaction().unwrap();
        let mut same_id = base_item(7, "intruder");
        same_id.eagle_id = EagleId("OTHER000000001".into());
        assert!(
            insert_new_item_in_tx(&tx, &same_id).is_err(),
            "id collision errors"
        );
        let mut same_eagle = base_item(8, "intruder");
        same_eagle.eagle_id = EagleId("EAGLE00000007".into());
        assert!(
            insert_new_item_in_tx(&tx, &same_eagle).is_err(),
            "eagle_id collision errors"
        );
        drop(tx);

        let kept = db.get_item(ItemId(7)).unwrap().unwrap();
        assert_eq!(kept.name, "original");
        assert_eq!(kept.eagle_id.0, "EAGLE00000007");

        let tx = db.conn_mut().transaction().unwrap();
        insert_new_item_in_tx(&tx, &base_item(9, "fresh")).unwrap();
        upsert_item_in_tx(&tx, &base_item(7, "renamed")).unwrap();
        tx.commit().unwrap();
        assert_eq!(db.get_item(ItemId(7)).unwrap().unwrap().name, "renamed");
        assert_eq!(db.get_item(ItemId(9)).unwrap().unwrap().name, "fresh");
    }

    fn edited_mask(db: &PhoenixDb, id: u32) -> i64 {
        db.conn()
            .query_row("SELECT suzaku_edited FROM items WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[test]
    fn edit_trigger_marks_only_the_fields_that_really_changed() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        db.upsert_items_batch(&[base_item(1, "a")]).unwrap();
        assert_eq!(edited_mask(&db, 1), 0, "an insert marks nothing");

        // Same value written again: no mark.
        db.conn()
            .execute("UPDATE items SET name = 'a', rating = 0 WHERE id = 1", [])
            .unwrap();
        assert_eq!(edited_mask(&db, 1), 0);

        db.conn()
            .execute("UPDATE items SET name = 'b' WHERE id = 1", [])
            .unwrap();
        assert_eq!(edited_mask(&db, 1), 1);
        db.conn()
            .execute("UPDATE items SET rating = 3, url = 'u' WHERE id = 1", [])
            .unwrap();
        assert_eq!(edited_mask(&db, 1), 1 | 2 | 8);
        db.conn()
            .execute(
                "UPDATE items SET annotation = 'n', trashed_at_ms = 5 WHERE id = 1",
                [],
            )
            .unwrap();
        assert_eq!(edited_mask(&db, 1), 1 | 2 | 4 | 8 | 16);
        // Re-stamping an already trashed item is not a trash-state change.
        db.conn()
            .execute("UPDATE items SET suzaku_edited = 0 WHERE id = 1", [])
            .unwrap();
        db.conn()
            .execute("UPDATE items SET trashed_at_ms = 9 WHERE id = 1", [])
            .unwrap();
        assert_eq!(edited_mask(&db, 1), 0);
        // Fields the sync preserves independently never mark.
        db.conn()
            .execute("UPDATE items SET favourite = 1, seen = 1 WHERE id = 1", [])
            .unwrap();
        assert_eq!(edited_mask(&db, 1), 0);

        // An upsert that rewrites the row (the Eagle sync's path) fires the trigger, which is
        // why the sync restamps the mask itself afterwards.
        let mut item = base_item(1, "from-eagle");
        item.rating = 4;
        db.upsert_items_batch(&[item]).unwrap();
        assert_eq!(edited_mask(&db, 1), 1 | 2 | 4 | 8 | 16);
    }

    // ── Id allocation: no write path may overwrite another item's row ───────────────────────

    #[test]
    fn allocated_ids_skip_live_rows_and_tombstones() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        assert_eq!(next_free_item_id_in_tx(db.conn()).unwrap(), 1);
        db.upsert_items_batch(&[base_item(1, "a"), base_item(2, "b")])
            .unwrap();
        db.conn()
            .execute("DELETE FROM items WHERE id = 2", [])
            .unwrap();
        // Id 2 is tombstoned: it must not come back as a different item.
        assert_eq!(next_free_item_id_in_tx(db.conn()).unwrap(), 3);
        let mut fresh = base_item(0, "fresh");
        fresh.eagle_id = EagleId("FRESH00000001".into());
        let id = insert_item_allocating_id(&mut db, &fresh).unwrap();
        assert_eq!(id, ItemId(3));
        assert_eq!(db.get_item(id).unwrap().unwrap().name, "fresh");
    }

    #[test]
    fn two_connections_allocating_ids_never_overwrite_each_other() {
        // Two processes in miniature: separate connections on one file, each allocating and
        // inserting in a loop. Reading MAX(id)+1 outside the write transaction (the old daemon
        // upload) loses rows here: the second writer's upsert replaced the first's item.
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("race.db");
        drop(PhoenixDb::open(&path).expect("create"));
        let per_thread = 150u32;
        let handles: Vec<_> = ["AAAA", "BBBB"]
            .into_iter()
            .map(|prefix| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut db = PhoenixDb::open(&path).expect("open");
                    for n in 0..per_thread {
                        let mut item = base_item(0, &format!("{prefix}{n}"));
                        item.eagle_id = EagleId(format!("{prefix}{n:09}"));
                        insert_item_allocating_id(&mut db, &item).expect("insert");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let db = PhoenixDb::open(&path).expect("reopen");
        assert_eq!(db.count_items(true).unwrap(), u64::from(per_thread) * 2);
        let distinct_eagle: i64 = db
            .conn()
            .query_row("SELECT COUNT(DISTINCT eagle_id) FROM items", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(distinct_eagle, i64::from(per_thread) * 2);
    }

    #[test]
    fn a_stale_allocated_id_is_an_error_never_an_overwrite() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("stale.db");
        let mut other = PhoenixDb::open(&path).expect("open");
        let mut db = PhoenixDb::open(&path).expect("open");
        // `db` reads the next id the unsafe way (outside a write transaction) ...
        let stale = next_free_item_id_in_tx(db.conn()).unwrap();
        // ... another process takes it ...
        let mut winner = base_item(stale, "winner");
        winner.eagle_id = EagleId("WINNER0000001".into());
        other.upsert_items_batch(&[winner]).unwrap();
        // ... and the late plain insert fails instead of replacing it.
        let tx = db.conn_mut().transaction().unwrap();
        let mut late = base_item(stale, "late");
        late.eagle_id = EagleId("LATE000000001".into());
        assert!(insert_new_item_in_tx(&tx, &late).is_err());
        drop(tx);
        assert_eq!(db.get_item(ItemId(stale)).unwrap().unwrap().name, "winner");
    }

    // ── Adopt writes: stable ids, Suzaku edits and the edit mask survive ─────────────────────

    #[derive(Clone)]
    struct Entry(&'static str, &'static str);

    fn adopt(db: &mut PhoenixDb, entries: &[Entry]) -> usize {
        write_adopted_items(
            db,
            entries,
            |e| e.0,
            |e, id| {
                let mut item = base_item(id.0, e.1);
                item.eagle_id = EagleId(e.0.to_string());
                item.rating = 3;
                item
            },
        )
        .unwrap()
    }

    #[test]
    fn adopt_allocates_new_ids_in_the_transaction_and_keeps_existing_ids() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let mut taken = base_item(5, "taken");
        taken.eagle_id = EagleId("TAKEN00000005".into());
        db.upsert_items_batch(&[taken]).unwrap();
        adopt(
            &mut db,
            &[
                Entry("NEW0000000001", "x"),
                Entry("TAKEN00000005", "retaken"),
            ],
        );
        let id_of = |eagle: &str| -> u32 {
            db.conn()
                .query_row("SELECT id FROM items WHERE eagle_id = ?1", [eagle], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        assert_eq!(
            id_of("TAKEN00000005"),
            5,
            "an existing Eagle item keeps its id"
        );
        assert_eq!(
            id_of("NEW0000000001"),
            6,
            "a new one goes above every id in use"
        );
        assert_eq!(db.get_item(ItemId(5)).unwrap().unwrap().name, "retaken");
    }

    #[test]
    fn re_adopting_never_marks_eagle_values_as_suzaku_edits() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        adopt(&mut db, &[Entry("EAGLE0000000A", "from-eagle")]);
        assert_eq!(edited_mask(&db, 1), 0);
        // The user renames in Suzaku; Eagle renames the other copy later. A re-adopt must keep
        // the Suzaku name, keep the mask exactly as it was, and not mark the rating either.
        db.conn()
            .execute("UPDATE items SET name = 'mine' WHERE id = 1", [])
            .unwrap();
        assert_eq!(edited_mask(&db, 1), 1);
        adopt(&mut db, &[Entry("EAGLE0000000A", "eagle-renamed")]);
        let item = db.get_item(ItemId(1)).unwrap().unwrap();
        assert_eq!(item.name, "mine", "a field edited in Suzaku wins");
        assert_eq!(
            edited_mask(&db, 1),
            1,
            "only what the user edited stays marked"
        );

        // An untouched item follows Eagle on every re-adopt, and stays unmarked.
        adopt(&mut db, &[Entry("EAGLE0000000B", "one")]);
        adopt(&mut db, &[Entry("EAGLE0000000B", "two")]);
        let b: u32 = db
            .conn()
            .query_row(
                "SELECT id FROM items WHERE eagle_id = 'EAGLE0000000B'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(db.get_item(ItemId(b)).unwrap().unwrap().name, "two");
        assert_eq!(edited_mask(&db, b), 0, "the name keeps following Eagle");
        adopt(&mut db, &[Entry("EAGLE0000000B", "three")]);
        assert_eq!(db.get_item(ItemId(b)).unwrap().unwrap().name, "three");
    }

    #[test]
    fn re_adopt_reads_edits_under_the_writer_transaction_and_restores_each_mask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two-writers.db");
        let mut db = PhoenixDb::open(&path).unwrap();
        let other = PhoenixDb::open(&path).unwrap();
        other
            .conn()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        adopt(&mut db, &[Entry("A", "initial")]);
        other
            .conn()
            .execute_batch(
                "UPDATE items SET rating=5, url='mine' WHERE id=1;
             UPDATE items SET suzaku_edited=suzaku_edited | 32 | 64 WHERE id=1;",
            )
            .unwrap();
        // Two versions in a cache chunk must not mistake the first import for a user edit.
        write_adopted_items(
            &mut db,
            &[Entry("A", "first"), Entry("A", "last")],
            |entry| entry.0,
            |entry, id| {
                let err = other
                    .conn()
                    .execute("UPDATE items SET rating=2 WHERE id=1", [])
                    .unwrap_err();
                assert_eq!(
                    err.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy)
                );
                let mut item = base_item(id.0, entry.1);
                item.eagle_id = EagleId(entry.0.into());
                item.trashed_at_ms = Some(if entry.1 == "first" { 100 } else { 200 });
                item
            },
        )
        .unwrap();
        let item = db.get_item(ItemId(1)).unwrap().unwrap();
        assert_eq!(item.name, "last");
        assert_eq!(item.rating, 5);
        assert_eq!(item.url.as_deref(), Some("mine"));
        assert_eq!(item.trashed_at_ms, Some(100));
        assert_eq!(edited_mask(&db, 1), 2 | 8 | 64);
        adopt(&mut db, &[Entry("A", "restored")]);
        assert_eq!(db.get_item(ItemId(1)).unwrap().unwrap().trashed_at_ms, None);
        other
            .conn()
            .execute("UPDATE items SET trashed_at_ms=300 WHERE id=1", [])
            .unwrap();
        adopt(&mut db, &[Entry("A", "still live upstream")]);
        assert_eq!(
            db.get_item(ItemId(1)).unwrap().unwrap().trashed_at_ms,
            Some(300)
        );
        assert_eq!(edited_mask(&db, 1), 2 | 8 | 16 | 64);
    }

    // ── Re-adopt relations: local edits win until Eagle has them, then Eagle wins again ──────

    /// Adopt Eagle item `EAGLEREL00001` carrying these confirmed tags and folders.
    fn adopt_relations(db: &mut PhoenixDb, tags: &[u32], folders: &[u32]) {
        write_adopted_items(
            db,
            &[()],
            |_| "EAGLEREL00001",
            |_, id| {
                let mut item = base_item(id.0, "rel");
                item.eagle_id = EagleId("EAGLEREL00001".into());
                item.tags = tags
                    .iter()
                    .map(|&t| TagAssignment {
                        tag_id: TagId(t),
                        suggested: false,
                        provenance: provenance("eagle-import"),
                    })
                    .collect();
                item.folders = folders.iter().map(|&f| FolderId(f)).collect();
                item
            },
        )
        .unwrap();
    }

    fn relations_db() -> PhoenixDb {
        let db = PhoenixDb::open_in_memory().unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO tags (id, name) VALUES (1, 'one'), (2, 'two'), (3, 'three');
                 INSERT INTO folders (id, eagle_id, name) VALUES (1, 'F1', 'F1'), (2, 'F2', 'F2'), (3, 'F3', 'F3');",
            )
            .unwrap();
        db
    }

    fn relations(db: &PhoenixDb) -> (Vec<(u32, bool)>, Vec<u32>, bool) {
        let c = db.conn();
        let tags = c
            .prepare("SELECT tag_id, suggested FROM item_tags WHERE item_id=1 ORDER BY 1")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let folders = c
            .prepare("SELECT folder_id FROM item_folders WHERE item_id=1 ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let queued = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM eagle_dirty WHERE item_id=1)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (tags, folders, queued)
    }

    #[test]
    fn eagle_edits_win_again_once_a_local_relation_edit_reached_eagle() {
        let mut db = relations_db();
        adopt_relations(&mut db, &[1, 2], &[1, 2]);
        db.conn()
            .execute_batch(
                "DELETE FROM eagle_dirty;
                 DELETE FROM item_tags WHERE item_id=1 AND tag_id=1;
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                   VALUES (1, 3, 0, 'user', 5);
                 DELETE FROM item_folders WHERE item_id=1 AND folder_id=1;
                 INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 3, 0);",
            )
            .unwrap();
        // Eagle has not seen the edits: they win and stay queued, on every pass.
        for _ in 0..2 {
            adopt_relations(&mut db, &[1, 2], &[1, 2]);
            assert_eq!(
                relations(&db),
                (vec![(2, false), (3, false)], vec![2, 3], true)
            );
        }
        // Sync to Eagle writes the item and drains its queue entry.
        db.conn().execute("DELETE FROM eagle_dirty", []).unwrap();
        crate::sync_tracking::clear_synced_relations(db.conn(), &[1]).unwrap();
        // Eagle then reverts all four edits. Eagle wins, and the rewrite queues nothing.
        adopt_relations(&mut db, &[1, 2], &[1, 2]);
        assert_eq!(
            relations(&db),
            (vec![(1, false), (2, false)], vec![1, 2], false)
        );

        // An edit expires as soon as Eagle's list agrees, even without Sync to Eagle.
        db.conn()
            .execute_batch(
                "DELETE FROM item_tags WHERE item_id=1 AND tag_id=2;
                 DELETE FROM item_folders WHERE item_id=1 AND folder_id=2;",
            )
            .unwrap();
        adopt_relations(&mut db, &[1], &[1]);
        adopt_relations(&mut db, &[1, 2], &[1, 2]);
        assert_eq!(
            relations(&db),
            (vec![(1, false), (2, false)], vec![1, 2], true)
        );
    }

    #[test]
    fn a_tag_eagle_confirms_replaces_a_pending_suggestion_unless_the_user_withdrew_it() {
        let mut db = relations_db();
        adopt_relations(&mut db, &[], &[]);
        db.conn()
            .execute(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
                 VALUES (1, 1, 1, 'ai:test', 5, 8000)",
                [],
            )
            .unwrap();
        adopt_relations(&mut db, &[1], &[]);
        let item = db.get_item(ItemId(1)).unwrap().unwrap();
        assert_eq!(
            item.tags,
            vec![TagAssignment {
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("eagle-import"),
            }]
        );
        // The user turns the confirmed tag back into a suggestion before Eagle sees that.
        db.conn()
            .execute("UPDATE item_tags SET suggested=1 WHERE item_id=1", [])
            .unwrap();
        adopt_relations(&mut db, &[1], &[]);
        assert_eq!(relations(&db).0, vec![(1, true)]);
    }

    #[test]
    fn a_catalog_from_before_relation_tracking_keeps_its_local_tags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let mut db = PhoenixDb::open(&path).unwrap();
            db.conn()
                .execute_batch("INSERT INTO tags (id, name) VALUES (1, 'eagle'), (2, 'mine');")
                .unwrap();
            adopt_relations(&mut db, &[1], &[]);
            // What an older binary leaves behind: a user tag, no edit rows and no queue.
            db.conn()
                .execute_batch(
                    "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                       VALUES (1, 2, 0, 'user', 5);
                     DELETE FROM eagle_tag_edits;
                     DELETE FROM eagle_dirty;
                     DELETE FROM schema_meta WHERE key='eagle_relation_tracking';",
                )
                .unwrap();
        }
        let mut db = PhoenixDb::open(&path).unwrap();
        adopt_relations(&mut db, &[1], &[]);
        assert_eq!(relations(&db).0, vec![(1, false), (2, false)]);
        // Once Eagle has it, an Eagle removal wins.
        adopt_relations(&mut db, &[1, 2], &[]);
        adopt_relations(&mut db, &[1], &[]);
        assert_eq!(relations(&db).0, vec![(1, false)]);
    }

    #[test]
    fn upgrading_seeds_edits_only_for_items_still_queued() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        // What a binary without relation tracking leaves behind after the first sync.
        let downgrade = |db: &PhoenixDb| {
            db.conn()
                .execute_batch(
                    "DELETE FROM eagle_tag_edits;
                     DELETE FROM eagle_folder_edits;
                     DELETE FROM schema_meta WHERE key='eagle_relation_tracking';
                     INSERT OR REPLACE INTO schema_meta VALUES ('eagle_dirty_seeded', '1');",
                )
                .unwrap();
        };
        {
            let mut db = PhoenixDb::open(&path).unwrap();
            db.conn()
                .execute_batch(
                    "INSERT INTO tags (id, name) VALUES (1, 'eagle'), (2, 'mine');
                     INSERT INTO folders (id, eagle_id, name) VALUES (1, 'F1', 'F1'), (2, 'F2', 'F2');",
                )
                .unwrap();
            adopt_relations(&mut db, &[1], &[1]);
            // Local additions Eagle has not received: the item is still queued.
            db.conn()
                .execute_batch(
                    "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                       VALUES (1, 2, 0, 'user', 5);
                     INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 2, 0);",
                )
                .unwrap();
            downgrade(&db);
        }
        let mut db = PhoenixDb::open(&path).unwrap();
        adopt_relations(&mut db, &[1], &[1]);
        assert_eq!(
            relations(&db),
            (vec![(1, false), (2, false)], vec![1, 2], true),
            "queued additions survive the upgrade"
        );
        // Sync to Eagle wrote them; Eagle later dropped both. An upgrade now must not
        // resurrect them, as the item is no longer queued.
        db.conn().execute("DELETE FROM eagle_dirty", []).unwrap();
        crate::sync_tracking::clear_synced_relations(db.conn(), &[1]).unwrap();
        downgrade(&db);
        drop(db);
        let mut db = PhoenixDb::open(&path).unwrap();
        adopt_relations(&mut db, &[1], &[1]);
        assert_eq!(relations(&db), (vec![(1, false)], vec![1], false));
    }

    #[test]
    fn re_adopt_never_brings_back_a_deleted_item() {
        let mut db = PhoenixDb::open_in_memory().unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO deleted_items (eagle_id, item_id, deleted_at_ms, reimportable)
                 VALUES ('HARD', 1, 1, 0), ('SOFT', 2, 1, 1), ('BACK', 3, 1, 1);",
            )
            .unwrap();
        let entries = [
            ("HARD", None),
            ("SOFT", Some(7)),
            ("BACK", None),
            ("NEW", None),
        ];
        let written = write_adopted_items(
            &mut db,
            &entries,
            |e| e.0,
            |e, id| {
                let mut item = base_item(id.0, e.0);
                item.eagle_id = EagleId(e.0.into());
                item.trashed_at_ms = e.1;
                item
            },
        )
        .unwrap();
        assert_eq!(written, 2);
        let names: Vec<(u32, String)> = db
            .conn()
            .prepare("SELECT id, eagle_id FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(names, vec![(4, "BACK".into()), (5, "NEW".into())]);
    }

    #[test]
    fn adopting_while_another_connection_inserts_never_overwrites() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("adopt-race.db");
        drop(PhoenixDb::open(&path).expect("create"));
        let sync_path = path.clone();
        let sync = std::thread::spawn(move || {
            let mut db = PhoenixDb::open(&sync_path).expect("open");
            for n in 0..120u32 {
                let mut item = base_item(0, "synced");
                item.eagle_id = EagleId(format!("SYNC{n:09}"));
                insert_item_allocating_id(&mut db, &item).expect("insert");
            }
        });
        let mut db = PhoenixDb::open(&path).expect("open");
        let entries: Vec<Entry> = (0..120u32)
            .map(|n| {
                Entry(
                    Box::leak(format!("ADOPT{n:08}").into_boxed_str()),
                    "adopted",
                )
            })
            .collect();
        for chunk in entries.chunks(7) {
            adopt(&mut db, chunk);
        }
        sync.join().unwrap();
        assert_eq!(
            db.count_items(true).unwrap(),
            240,
            "no row replaced another"
        );
    }

    // ── Purges leave the trash the Eagle sync created alone ─────────────────────────────────

    #[test]
    fn purging_skips_eagle_items_the_sync_trashed_but_not_the_users_or_uploads() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let eagle_json = Some(r#"{"id":"X","lastModified":5}"#.to_string());
        let mut synced = base_item(1, "synced trash");
        synced.trashed_at_ms = Some(10);
        synced.eagle_extra_json = eagle_json.clone();
        let mut user_trashed = base_item(2, "user trash");
        user_trashed.trashed_at_ms = Some(10);
        user_trashed.eagle_extra_json = eagle_json.clone();
        let mut upload = base_item(3, "upload trash");
        upload.trashed_at_ms = Some(10);
        let mut live = base_item(4, "live");
        live.eagle_extra_json = eagle_json;
        db.upsert_items_batch(&[synced, user_trashed, upload, live])
            .unwrap();
        // The sync's mirror of Eagle's trash leaves the trash bit clear; the user's does not.
        db.conn()
            .execute("UPDATE items SET suzaku_edited = 0", [])
            .unwrap();
        db.conn()
            .execute("UPDATE items SET suzaku_edited = 16 WHERE id = 2", [])
            .unwrap();
        assert_eq!(db.purge_expired_trash(1_000).unwrap(), 2);
        assert!(
            db.get_item(ItemId(1)).unwrap().is_some(),
            "sync trash survives the purge"
        );
        assert!(
            db.get_item(ItemId(2)).unwrap().is_none(),
            "the user's trash is purged"
        );
        assert!(
            db.get_item(ItemId(3)).unwrap().is_none(),
            "an upload's trash is purged"
        );
        assert!(db.get_item(ItemId(4)).unwrap().is_some());
    }

    #[test]
    fn purging_deletes_items_flagged_missing_and_leaves_a_reimportable_tombstone() {
        // Eagle deleted these for good: without this they would sit in the Suzaku trash forever.
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let eagle_json = Some(r#"{"id":"X","lastModified":5}"#.to_string());
        let mut missing = base_item(1, "gone from Eagle");
        missing.trashed_at_ms = Some(10);
        missing.eagle_extra_json = eagle_json.clone();
        let mut eagle_trash = base_item(2, "still in Eagle's trash");
        eagle_trash.trashed_at_ms = Some(10);
        eagle_trash.eagle_extra_json = eagle_json;
        db.upsert_items_batch(&[missing, eagle_trash]).unwrap();
        // 32 = flagged missing by the sync; 0 = Eagle's own trash mirrored in.
        db.conn()
            .execute("UPDATE items SET suzaku_edited = 32 WHERE id = 1", [])
            .unwrap();
        db.conn()
            .execute("UPDATE items SET suzaku_edited = 0 WHERE id = 2", [])
            .unwrap();
        assert_eq!(db.purge_expired_trash(1_000).unwrap(), 1);
        assert!(
            db.get_item(ItemId(1)).unwrap().is_none(),
            "gone for good: purged"
        );
        assert!(
            db.get_item(ItemId(2)).unwrap().is_some(),
            "Eagle still has it in its trash: protected"
        );
        assert_eq!(
            reimportable(&db, "EAGLE00000001"),
            1,
            "it comes back if it ever reappears in Eagle"
        );
    }

    // ── Soft tombstones: sync-created trash stays recoverable ───────────────────────────────

    fn reimportable(db: &PhoenixDb, eagle: &str) -> i64 {
        db.conn()
            .query_row(
                "SELECT reimportable FROM deleted_items WHERE eagle_id = ?1",
                [eagle],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn purging_trash_the_user_did_not_create_leaves_a_reimportable_tombstone() {
        let mut db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let mut synced = base_item(1, "eagle-trashed");
        synced.trashed_at_ms = Some(10);
        let mut by_user = base_item(2, "user-trashed");
        by_user.trashed_at_ms = Some(10);
        let live = base_item(3, "live");
        db.upsert_items_batch(&[synced, by_user, live]).unwrap();
        // The sync mirrored Eagle's trash: no user edit bit. The user trashed item 2 himself.
        db.conn()
            .execute("UPDATE items SET suzaku_edited = 0 WHERE id = 1", [])
            .unwrap();
        db.conn()
            .execute("UPDATE items SET suzaku_edited = 16 WHERE id = 2", [])
            .unwrap();
        db.conn()
            .execute("DELETE FROM items WHERE id IN (1, 2, 3)", [])
            .unwrap();
        assert_eq!(
            reimportable(&db, "EAGLE00000001"),
            1,
            "sync trash: re-importable"
        );
        assert_eq!(
            reimportable(&db, "EAGLE00000002"),
            0,
            "the user's own delete sticks"
        );
        assert_eq!(
            reimportable(&db, "EAGLE00000003"),
            0,
            "a live item that was deleted sticks"
        );
    }

    #[test]
    fn migrating_a_v7_database_adds_the_tombstone_flag_and_keeps_old_tombstones_hard() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("v7.db");
        {
            let mut conn = rusqlite::Connection::open(&path).unwrap();
            for sql in [
                crate::schema::MIGRATION_0001_INIT,
                crate::schema::MIGRATION_0002_SORT_INDEXES,
                crate::schema::MIGRATION_0003_DELETED_ITEMS,
                crate::schema::MIGRATION_0004_PERF_INDEXES,
                crate::schema::MIGRATION_0005_FILTER_INDEXES,
            ] {
                conn.execute_batch(sql).unwrap();
            }
            crate::schema::apply_0006_suzaku_edited(&conn).unwrap();
            conn.execute_batch(crate::schema::MIGRATION_0007_ITEM_EDITS)
                .unwrap();
            conn.execute_batch(
                "INSERT INTO deleted_items (eagle_id, item_id, deleted_at_ms) VALUES ('OLD', 9, 1);
                 INSERT INTO schema_meta (key, value) VALUES ('schema_version', '7');
                 PRAGMA user_version = 7;",
            )
            .unwrap();
            drop(conn.transaction().unwrap());
        }
        let db = PhoenixDb::open(&path).expect("migrates");
        assert_eq!(
            reimportable(&db, "OLD"),
            0,
            "an old tombstone stays a hard one"
        );
        assert_eq!(next_free_item_id_in_tx(db.conn()).unwrap(), 10);
    }

    #[test]
    fn get_item_summaries_matches_get_item_and_preserves_order_and_duplicates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("summaries.db");
        let mut db = PhoenixDb::open(&path).expect("open db");
        seed_folder(&db, 10, "root");
        seed_folder(&db, 20, "sub");
        seed_tag(&db, 1, "ignored-by-summary");

        let mut a = base_item(1, "alpha");
        a.ext = "png".into();
        a.kind = MediaKind::AnimatedImage;
        a.size_bytes = 4096;
        a.width = 640;
        a.height = 480;
        a.duration_ms = Some(1200);
        a.created_at_ms = 111;
        a.rating = 4;
        a.content_rating = ContentRating::Suggestive;
        a.favourite = true;
        a.seen = true;
        a.folders = vec![FolderId(20), FolderId(10)];
        a.tags = vec![TagAssignment {
            tag_id: TagId(1),
            suggested: false,
            provenance: provenance("user"),
        }];
        a.thumbhash = Some(vec![1, 2, 3]);
        a.palettes = vec![
            ColorSwatch {
                r: 10,
                g: 20,
                b: 30,
                ratio: 0.7,
                oklab_bin: 4,
            },
            ColorSwatch {
                r: 200,
                g: 100,
                b: 50,
                ratio: 0.3,
                oklab_bin: 9,
            },
        ];

        let mut b = base_item(2, "beta");
        b.size_bytes = 2048;
        b.folders = vec![FolderId(10)];

        let mut c = base_item(3, "gamma");
        c.kind = MediaKind::Video;
        c.duration_ms = Some(99_000);
        c.thumbhash = Some(vec![9, 8]);

        db.upsert_items_batch(&[a, b, c]).expect("upsert");

        let reader = PhoenixDb::open_reader(&path).expect("open reader");
        assert!(reader.get_item_summaries(&[]).expect("empty").is_empty());
        assert!(
            reader
                .get_item_summaries(&[ItemId(404), ItemId(405)])
                .expect("all missing")
                .is_empty()
        );

        let requested = [ItemId(3), ItemId(999), ItemId(1), ItemId(2), ItemId(1)];
        let got = reader.get_item_summaries(&requested).expect("summaries");
        let expected_ids = [ItemId(3), ItemId(1), ItemId(2), ItemId(1)];
        assert_eq!(got.len(), expected_ids.len());
        for (summary, expected_id) in got.iter().zip(expected_ids) {
            let full = db.get_item(expected_id).expect("get_item").expect("exists");
            assert_eq!(summary.id, full.id);
            assert_eq!(summary.name, full.name);
            assert_eq!(summary.ext, full.ext);
            assert_eq!(summary.kind, full.kind);
            assert_eq!(summary.size_bytes, full.size_bytes);
            assert_eq!(summary.width, full.width);
            assert_eq!(summary.height, full.height);
            assert_eq!(summary.duration_ms, full.duration_ms);
            assert_eq!(summary.created_at_ms, full.created_at_ms);
            assert_eq!(summary.rating, full.rating);
            assert_eq!(summary.content_rating, full.content_rating);
            assert_eq!(summary.favourite, full.favourite);
            assert_eq!(summary.seen, full.seen);
            assert_eq!(summary.folders, full.folders);
            assert_eq!(summary.thumbhash, full.thumbhash);
            assert_eq!(summary.palettes, full.palettes);
        }

        // Also works cleanly without nested-tx errors when called inside an active transaction.
        let tx = rusqlite::Transaction::new_unchecked(
            reader.conn(),
            rusqlite::TransactionBehavior::Deferred,
        )
        .expect("begin deferred");
        let in_tx = reader
            .get_item_summaries(&[ItemId(1), ItemId(3)])
            .expect("in-tx summaries");
        assert_eq!(in_tx.len(), 2);
        assert_eq!(in_tx[0].id, ItemId(1));
        assert_eq!(in_tx[1].id, ItemId(3));
        drop(tx);
    }

    #[test]
    fn get_item_summaries_handles_batches_larger_than_sqlite_variable_limit() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        let items: Vec<Item> = (1..=1_100u32)
            .map(|id| base_item(id, &format!("item-{id}")))
            .collect();
        db.upsert_items_batch(&items).expect("upsert");

        let requested: Vec<ItemId> = (1..=1_100u32).rev().map(ItemId).collect();
        let summaries = db.get_item_summaries(&requested).expect("large batch");
        assert_eq!(summaries.len(), 1_100);
        assert_eq!(summaries.first().unwrap().id, ItemId(1_100));
        assert_eq!(summaries.last().unwrap().id, ItemId(1));
    }

    #[test]
    fn get_item_thumb_meta_projects_dimensions_and_optional_thumbhash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("thumbs.db");
        let mut db = PhoenixDb::open(&path).expect("open db");

        let mut a = base_item(1, "a");
        a.width = 800;
        a.height = 600;
        a.thumbhash = Some(vec![7, 8, 9]);

        let mut b = base_item(2, "b");
        b.width = 1920;
        b.height = 1080;
        b.thumbhash = None;

        db.upsert_items_batch(&[a, b]).expect("upsert");
        let reader = PhoenixDb::open_reader(&path).expect("reader");

        assert!(
            reader
                .get_item_thumb_meta(&[], true)
                .expect("empty")
                .is_empty()
        );

        let requested = [ItemId(2), ItemId(404), ItemId(1), ItemId(2)];
        let with_hash = reader
            .get_item_thumb_meta(&requested, true)
            .expect("with hash");
        assert_eq!(
            with_hash,
            vec![
                ItemThumbMeta {
                    id: ItemId(2),
                    width: 1920,
                    height: 1080,
                    thumbhash: None,
                },
                ItemThumbMeta {
                    id: ItemId(1),
                    width: 800,
                    height: 600,
                    thumbhash: Some(vec![7, 8, 9]),
                },
                ItemThumbMeta {
                    id: ItemId(2),
                    width: 1920,
                    height: 1080,
                    thumbhash: None,
                },
            ]
        );

        let without_hash = reader
            .get_item_thumb_meta(&[ItemId(1), ItemId(2)], false)
            .expect("without hash");
        assert_eq!(
            without_hash,
            vec![
                ItemThumbMeta {
                    id: ItemId(1),
                    width: 800,
                    height: 600,
                    thumbhash: None,
                },
                ItemThumbMeta {
                    id: ItemId(2),
                    width: 1920,
                    height: 1080,
                    thumbhash: None,
                },
            ]
        );
    }

    #[test]
    fn get_item_pins_wal_snapshot_and_works_inside_explicit_transaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("get-item-snapshot.db");
        let mut writer = PhoenixDb::open(&path).expect("open writer");
        seed_folder(&writer, 1, "before-folder");
        seed_folder(&writer, 2, "after-folder");
        seed_tag(&writer, 1, "before-tag");
        seed_tag(&writer, 2, "after-tag");

        let mut before = base_item(1, "before");
        before.folders = vec![FolderId(1)];
        before.tags = vec![TagAssignment {
            tag_id: TagId(1),
            suggested: false,
            provenance: provenance("user"),
        }];
        before.palettes = vec![ColorSwatch {
            r: 10,
            g: 20,
            b: 30,
            ratio: 1.0,
            oklab_bin: 1,
        }];
        writer
            .upsert_items_batch(std::slice::from_ref(&before))
            .expect("seed before");

        let mut after = base_item(1, "after");
        after.folders = vec![FolderId(2)];
        after.tags = vec![TagAssignment {
            tag_id: TagId(2),
            suggested: true,
            provenance: provenance("ai:auto-tagger"),
        }];
        after.palettes = vec![ColorSwatch {
            r: 200,
            g: 210,
            b: 220,
            ratio: 0.5,
            oklab_bin: 9,
        }];

        let reader = PhoenixDb::open_reader(&path).expect("open reader");
        assert!(reader.conn().is_autocommit());

        // Commit `after` right between the `items` SELECT and the relation SELECTs:
        // the deferred snapshot transaction must keep all four reads consistent with `before`.
        let writer_cell = std::cell::RefCell::new(writer);
        let reader_ref = &reader;
        let after_clone = after.clone();
        let snap = reader
            .get_item_with_hook(
                ItemId(1),
                Some(&|| {
                    assert!(
                        !reader_ref.conn().is_autocommit(),
                        "get_item must hold a snapshot transaction across multi-statement reads"
                    );
                    writer_cell
                        .borrow_mut()
                        .upsert_items_batch(std::slice::from_ref(&after_clone))
                        .expect("concurrent write");
                }),
            )
            .expect("get_item with hook")
            .expect("item exists");
        assert_eq!(snap, before);
        assert!(
            reader.conn().is_autocommit(),
            "get_item must release its snapshot transaction on return"
        );

        // Next autocommit read sees the committed `after` state.
        assert_eq!(
            reader.get_item(ItemId(1)).expect("after read"),
            Some(after.clone())
        );

        // Missing item returns None and leaves autocommit intact.
        assert!(reader.get_item(ItemId(999)).expect("missing").is_none());
        assert!(reader.conn().is_autocommit());

        // Calling get_item inside an active explicit transaction reuses that snapshot without
        // nesting errors and leaves the caller's transaction active.
        let mut third = base_item(1, "third");
        third.folders = vec![FolderId(1), FolderId(2)];
        third.tags = vec![
            TagAssignment {
                tag_id: TagId(1),
                suggested: false,
                provenance: provenance("user"),
            },
            TagAssignment {
                tag_id: TagId(2),
                suggested: false,
                provenance: provenance("user"),
            },
        ];

        let tx = rusqlite::Transaction::new_unchecked(
            reader.conn(),
            rusqlite::TransactionBehavior::Deferred,
        )
        .expect("begin explicit deferred tx");
        // Pin the caller's WAL snapshot on `after`.
        let _: i64 = reader
            .conn()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .expect("pin caller snapshot");
        writer_cell
            .borrow_mut()
            .upsert_items_batch(std::slice::from_ref(&third))
            .expect("write third while reader tx open");

        let in_tx = reader
            .get_item(ItemId(1))
            .expect("get_item in explicit tx")
            .expect("exists");
        assert_eq!(reader.get_items(&[ItemId(1)]).unwrap(), [after.clone()]);
        assert_eq!(in_tx, after);
        assert!(
            !reader.conn().is_autocommit(),
            "caller's explicit transaction must remain open"
        );
        drop(tx);
        assert!(reader.conn().is_autocommit());
        assert_eq!(
            reader.get_item(ItemId(1)).expect("post-tx read"),
            Some(third)
        );
    }

    #[test]
    fn batched_item_queries_use_primary_key_seeks() {
        let db = PhoenixDb::open_in_memory().expect("db");
        for (label, table, sql) in [
            ("full items", "items", FULL_ITEMS_SQL),
            ("full item tags", "item_tags", FULL_ITEM_TAGS_SQL),
            ("summaries", "items", ITEM_SUMMARIES_SQL),
            (
                "summary folders",
                "item_folders",
                ITEM_SUMMARIES_FOLDERS_SQL,
            ),
            (
                "summary palettes",
                "item_palettes",
                ITEM_SUMMARIES_PALETTES_SQL,
            ),
            (
                "thumb meta with hash",
                "items",
                ITEM_THUMB_META_WITH_HASH_SQL,
            ),
            ("thumb meta", "items", ITEM_THUMB_META_SQL),
        ] {
            let mut stmt = db
                .conn()
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .expect("prepare plan");
            let details: Vec<String> = stmt
                .query_map(["[1,2,3]"], |row| row.get::<_, String>(3))
                .expect("plan rows")
                .collect::<std::result::Result<_, _>>()
                .expect("collect plan");
            let bad: Vec<&String> = details
                .iter()
                .filter(|d| {
                    d.starts_with("SCAN items")
                        || d.starts_with("SCAN item_folders")
                        || d.starts_with("SCAN item_tags")
                        || d.starts_with("SCAN item_palettes")
                })
                .collect();
            assert!(bad.is_empty(), "{label} scanned full table: {details:?}");
            let expected_prefix = format!("SEARCH {table} USING ");
            assert!(
                details
                    .iter()
                    .any(|d| d.starts_with(&expected_prefix) && d.contains("PRIMARY KEY")),
                "{label} did not seek {table} via primary key: {details:?}"
            );
        }
    }

    #[test]
    fn stamp_aware_re_adoption_skips_unchanged_rows_and_preserves_precomputed_palette_keys() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        seed_folder(&db, 1, "F1");
        seed_tag(&db, 1, "alpha");

        #[derive(Clone)]
        struct StampedEntry {
            eagle_id: &'static str,
            name: &'static str,
            last_modified: Option<i64>,
            deleted: bool,
            palette_r: u8,
        }

        let build_count = std::cell::Cell::new(0usize);
        let run = |db: &mut PhoenixDb, entries: &[StampedEntry]| {
            write_adopted_eagle_items(
                db,
                entries,
                |e| e.eagle_id,
                |e| (e.last_modified, e.deleted),
                |e, id| {
                    build_count.set(build_count.get() + 1);
                    let mut item = base_item(id.0, e.name);
                    item.eagle_id = EagleId(e.eagle_id.to_string());
                    item.folders = vec![FolderId(1)];
                    item.tags = vec![TagAssignment {
                        tag_id: TagId(1),
                        suggested: false,
                        provenance: provenance("eagle-import"),
                    }];
                    item.trashed_at_ms = e.deleted.then_some(500);
                    item.eagle_extra_json = e
                        .last_modified
                        .map(|lm| format!(r#"{{"id":"{}","lastModified":{lm}}}"#, e.eagle_id));
                    item.palettes = vec![ColorSwatch {
                        r: e.palette_r,
                        g: 40,
                        b: 80,
                        ratio: 1.0,
                        oklab_bin: 7,
                    }];
                    item
                },
            )
            .expect("adopt")
        };

        let initial = [
            StampedEntry {
                eagle_id: "STAMP0000001",
                name: "one",
                last_modified: Some(1_000),
                deleted: false,
                palette_r: 120,
            },
            StampedEntry {
                eagle_id: "STAMP0000002",
                name: "two",
                last_modified: Some(2_000),
                deleted: false,
                palette_r: 200,
            },
        ];
        assert_eq!(run(&mut db, &initial), 2);
        assert_eq!(build_count.get(), 2);

        // Simulate desktop background colour indexer populating exact_bin & hue_bucket.
        db.conn()
            .execute(
                "UPDATE item_palettes SET exact_bin = 42, hue_bucket = 3",
                [],
            )
            .expect("set palette keys");

        // Re-adopt unchanged entries: 0 item builds, total reconciled still 2, palette keys intact.
        build_count.set(0);
        assert_eq!(run(&mut db, &initial), 2);
        assert_eq!(build_count.get(), 0, "unchanged items must fast-skip");
        let keys: Vec<(Option<i64>, Option<i64>)> = db
            .conn()
            .prepare("SELECT exact_bin, hue_bucket FROM item_palettes ORDER BY item_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(keys, vec![(Some(42), Some(3)), (Some(42), Some(3))]);

        // Even when an item's name & lastModified change without changing its palettes,
        // write_item_cached preserves exact_bin & hue_bucket!
        let renamed = [
            StampedEntry {
                name: "one-renamed",
                last_modified: Some(1_500),
                ..initial[0]
            },
            initial[1].clone(),
        ];
        build_count.set(0);
        assert_eq!(run(&mut db, &renamed), 2);
        assert_eq!(build_count.get(), 1, "only changed item rebuilt");
        assert_eq!(db.get_item(ItemId(1)).unwrap().unwrap().name, "one-renamed");
        let keys_after_rename: (Option<i64>, Option<i64>) = db
            .conn()
            .query_row(
                "SELECT exact_bin, hue_bucket FROM item_palettes WHERE item_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(keys_after_rename, (Some(42), Some(3)));

        // When palette swatches actually change, item_palettes is replaced and keys reset to NULL.
        let recoloured = [
            StampedEntry {
                palette_r: 250,
                last_modified: Some(1_900),
                ..renamed[0]
            },
            initial[1].clone(),
        ];
        assert_eq!(run(&mut db, &recoloured), 2);
        let keys_after_recolour: (Option<i64>, Option<i64>) = db
            .conn()
            .query_row(
                "SELECT exact_bin, hue_bucket FROM item_palettes WHERE item_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(keys_after_recolour, (None, None));
    }

    #[test]
    fn purge_trash_scoped_in_tx_deletes_via_returning_and_optionally_skips_kept_count() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        let eagle_json = Some(r#"{"id":"X","lastModified":5}"#.to_string());
        let mut eagle_trash = base_item(1, "eagle-trash");
        eagle_trash.trashed_at_ms = Some(10);
        eagle_trash.eagle_extra_json = eagle_json;
        let mut upload_a = base_item(2, "upload-a");
        upload_a.trashed_at_ms = Some(10);
        let mut upload_b = base_item(3, "upload-b");
        upload_b.trashed_at_ms = Some(10);
        db.upsert_items_batch(&[eagle_trash, upload_a, upload_b])
            .unwrap();
        db.conn()
            .execute("UPDATE items SET suzaku_edited = 0 WHERE id = 1", [])
            .unwrap();

        let scoped = purge_trash_scoped_in_tx(db.conn(), Some(&[2]), false).unwrap();
        assert_eq!(scoped.rows_deleted, 1);
        assert_eq!(scoped.eagle_ids, vec!["EAGLE00000002".to_string()]);
        assert_eq!(scoped.kept_synced, 0);
        assert!(db.get_item(ItemId(2)).unwrap().is_none());
        assert!(db.get_item(ItemId(3)).unwrap().is_some());

        let full = purge_trash_in_tx(db.conn(), None).unwrap();
        assert_eq!(full.rows_deleted, 1);
        assert_eq!(full.eagle_ids, vec!["EAGLE00000003".to_string()]);
        assert_eq!(full.kept_synced, 1);
    }

    #[test]
    fn search_fts_returns_ocr_matches_for_short_and_long_queries() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        let item1 = base_item(1, "img_0001");
        let item2 = base_item(2, "img_0002");
        db.upsert_items_batch(&[item1, item2]).unwrap();

        let ocr = crate::ocr::ItemOcrRow::from_extracted(
            ItemId(1),
            100,
            1024,
            "ECONNREFUSED on port 8080 東京",
            "apple-vision",
            1000,
        );
        crate::ocr::upsert_item_ocr(db.conn(), &ocr).unwrap();
        let empty = crate::ocr::ItemOcrRow::empty_probe(ItemId(2), 100, 1024, "apple-vision", 1000);
        crate::ocr::upsert_item_ocr(db.conn(), &empty).unwrap();

        assert_eq!(db.search_fts("ECONNREFUSED", 10).unwrap(), vec![ItemId(1)]);
        assert_eq!(db.search_fts("80", 10).unwrap(), vec![ItemId(1)]);
        assert_eq!(db.search_fts("東京", 10).unwrap(), vec![ItemId(1)]);
        assert!(db.search_fts("nonexistent", 10).unwrap().is_empty());
    }

    #[test]
    fn search_fts_hybrid_combines_fts5_with_short_token_post_filter() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        let mut match_both = base_item(1, "AI watercolor study");
        match_both.annotation = Some("soft wash".into());
        let only_long = base_item(2, "traditional watercolor study");
        let only_short = base_item(3, "AI concept sketch");
        let mut cross_field = base_item(4, "watercolor landscape");
        cross_field.annotation = Some("generated with AI".into());
        let mut ocr_cross = base_item(5, "2D figure");
        ocr_cross.trashed_at_ms = None;
        let mut trashed = base_item(6, "AI watercolor trashed");
        trashed.trashed_at_ms = Some(999);

        db.upsert_items_batch(&[
            match_both,
            only_long,
            only_short,
            cross_field,
            ocr_cross,
            trashed,
        ])
        .unwrap();

        let ocr_row = crate::ocr::ItemOcrRow::from_extracted(
            ItemId(5),
            100,
            1024,
            "watercolor brush notes 東京",
            "tesseract",
            1000,
        );
        crate::ocr::upsert_item_ocr(db.conn(), &ocr_row).unwrap();

        let mut hits = db.search_fts("AI watercolor", 10).unwrap();
        hits.sort_by_key(|id| id.0);
        assert_eq!(hits, vec![ItemId(1), ItemId(4)]);

        // Short token in name ("2D") + long token in OCR ("watercolor").
        assert_eq!(db.search_fts("2D watercolor", 10).unwrap(), vec![ItemId(5)]);
        // Short CJK token in OCR ("東京") + long token in name ("figure").
        assert_eq!(db.search_fts("東京 figure", 10).unwrap(), vec![ItemId(5)]);

        // Mixed query where long tokens span title/metadata ("2D watercolor") AND OCR ("chalk notes").
        let span_item = base_item(7, "2D watercolor");
        db.upsert_items_batch(&[span_item]).unwrap();
        let span_ocr = crate::ocr::ItemOcrRow::from_extracted(
            ItemId(7),
            100,
            1024,
            "chalk notes",
            "tesseract",
            1000,
        );
        crate::ocr::upsert_item_ocr(db.conn(), &span_ocr).unwrap();
        assert_eq!(
            db.search_fts("2D watercolor chalk", 10).unwrap(),
            vec![ItemId(7)]
        );
        assert_eq!(
            db.search_fts("watercolor chalk", 10).unwrap(),
            vec![ItemId(7)]
        );
    }

    #[test]
    fn search_fts_hybrid_plan_scans_fts_hits_first_without_sqlite_stat1() {
        let mut db = PhoenixDb::open_in_memory().expect("db");
        let item = base_item(1, "AI watercolor study");
        db.upsert_items_batch(&[item]).unwrap();

        // Wipe sqlite_stat1 and reload planner statistics so this tests the no-stat1 plan.
        db.conn()
            .execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;")
            .unwrap();
        let stat1_rows: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM sqlite_stat1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stat1_rows, 0);

        let sql = build_items_fts_sql(1, 1);
        let plan_sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = db.conn().prepare(&plan_sql).unwrap();
        let steps: Vec<String> = stmt
            .query_map(rusqlite::params!["\"watercolor\"", "%AI%", 50i64], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = steps.join(" | ");
        let scan_pos = steps
            .iter()
            .position(|s| s.contains("SCAN h"))
            .unwrap_or_else(|| panic!("expected SCAN h in plan: {joined}"));
        let pk_pos = steps
            .iter()
            .position(|s| s.contains("SEARCH i USING INTEGER PRIMARY KEY (rowid=?)"))
            .unwrap_or_else(|| {
                panic!("expected SEARCH i USING INTEGER PRIMARY KEY (rowid=?) in plan: {joined}")
            });
        assert!(
            scan_pos < pk_pos,
            "fts_hits must drive the outer loop before probing items by PK: {joined}"
        );
    }
}
