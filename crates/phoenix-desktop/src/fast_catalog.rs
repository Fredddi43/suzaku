//! High-speed in-memory Columnar + RoaringBitmap catalog for `phoenix-desktop`.
//!
//! Loads once asynchronously on a background thread via four sequential SQLite table scans
//! (`items`, `item_folders`, `item_tags`, `item_palettes`) — zero random seeks, zero joins —
//! and then serves every filter combination, recursive folder jump, sort order, and library count
//! in **< 2 ms** even on 1.5M–2M item libraries on external USB drives.
//!
//! Also classifies `item_palettes.(r, g, b, ratio)` directly into accurate perceptual color
//! buckets on load so existing Eagle-adopted databases filter by color accurately without
//! re-adoption.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use phoenix_core::{
    FolderId, ItemId, MediaKind, ParsedQuery, SortDir, SortKey, TagId, TagPredicate, clamp_rating,
    normalize_ext,
};
use rayon::prelude::*;
use roaring::RoaringBitmap;

use crate::item_store::{QuerySnapshot, prewarm_lookup_bg, scale_dims};
use crate::library::{LibraryCounts, LiveQuery};
use crate::state::{ColorFilterBucket, OrientationFilter};

/// Index mapping for `ColorFilterBucket` into `[RoaringBitmap; 9]`.
#[inline]
pub fn color_bucket_index(bucket: ColorFilterBucket) -> usize {
    match bucket {
        ColorFilterBucket::Red => 0,
        ColorFilterBucket::Orange => 1,
        ColorFilterBucket::Yellow => 2,
        ColorFilterBucket::Green => 3,
        ColorFilterBucket::Cyan => 4,
        ColorFilterBucket::Blue => 5,
        ColorFilterBucket::Purple => 6,
        ColorFilterBucket::Pink => 7,
        ColorFilterBucket::Monochrome => 8,
    }
}

/// Accurate perceptual sRGB -> [`ColorFilterBucket`] classification.
///
/// Works directly on `(r, g, b)` bytes stored in `item_palettes` so existing Eagle-adopted
/// databases (whose `oklab_bin` column was written with the old placeholder quantizer) still
/// match Red, Orange, Yellow, Green, Cyan, Blue, Purple, Pink, and Monochrome accurately.
pub fn classify_rgb_color(r: u8, g: u8, b: u8) -> ColorFilterBucket {
    let rf = f32::from(r) / 255.0;
    let gf = f32::from(g) / 255.0;
    let bf = f32::from(b) / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let lightness = 0.5 * (max + min);
    let sat = if delta <= 1e-5 {
        0.0
    } else {
        delta / (1.0 - (2.0 * lightness - 1.0).abs()).max(1e-5)
    };
    // Near-black, near-white, or low-saturation neutral grays belong to Monochrome.
    if sat < 0.14 || lightness < 0.08 || lightness > 0.94 || delta < 0.07 {
        return ColorFilterBucket::Monochrome;
    }
    let mut hue = if (max - rf).abs() <= 1e-5 {
        60.0 * (((gf - bf) / delta) % 6.0)
    } else if (max - gf).abs() <= 1e-5 {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    if hue < 0.0 {
        hue += 360.0;
    }
    if !(18.0..345.0).contains(&hue) {
        ColorFilterBucket::Red
    } else if hue < 44.0 {
        ColorFilterBucket::Orange
    } else if hue < 72.0 {
        ColorFilterBucket::Yellow
    } else if hue < 162.0 {
        ColorFilterBucket::Green
    } else if hue < 202.0 {
        ColorFilterBucket::Cyan
    } else if hue < 255.0 {
        ColorFilterBucket::Blue
    } else if hue < 295.0 {
        ColorFilterBucket::Purple
    } else {
        ColorFilterBucket::Pink
    }
}

#[inline]
fn orientation_index(orientation: OrientationFilter) -> usize {
    match orientation {
        OrientationFilter::Portrait => 0,
        OrientationFilter::Landscape => 1,
        OrientationFilter::Square => 2,
    }
}

#[inline]
fn classify_orientation(w: u32, h: u32) -> Option<usize> {
    if w == 0 || h == 0 {
        return None;
    }
    if h > w {
        Some(0) // Portrait
    } else if w > h {
        Some(1) // Landscape
    } else {
        Some(2) // Square
    }
}

/// Deterministic splitmix64 hash matching SQLite's random sort fallback.
#[inline]
fn random_rank(id: u32, seed: u64) -> u64 {
    let mut x = u64::from(id).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ seed;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// In-memory columnar + RoaringBitmap index of the entire library.
///
/// Every bitmap stores dense `slot: u32` (`0..ids.len()`), keeping bitmaps compact even when
/// Parses a non-empty search box string with the shared, lenient query DSL.
pub fn parse_search(search: &str) -> Option<ParsedQuery> {
    (!search.trim().is_empty()).then(|| ParsedQuery::parse_lenient(search))
}

/// Returns `search` with any valid `has:gps`, `-has:gps`, or `bbox:...` DSL tokens removed while
/// preserving quoted tokens and every other DSL operator / free-text word intact.
pub(crate) fn strip_gps_dsl_tokens(search: &str) -> String {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let flush = |seg: &mut String, out: &mut Vec<String>| {
        if seg.is_empty() {
            return;
        }
        let tok = std::mem::take(seg);
        let is_gps_op = ParsedQuery::parse(&tok)
            .ok()
            .is_some_and(|p| (p.has_gps.is_some() || p.gps_bbox.is_some()) && p.text.is_none());
        if !is_gps_op {
            out.push(tok);
        }
    };
    for ch in search.chars() {
        if ch == '"' {
            in_quote = !in_quote;
            cur.push(ch);
        } else if ch.is_whitespace() && !in_quote {
            flush(&mut cur, &mut out);
        } else {
            cur.push(ch);
        }
    }
    flush(&mut cur, &mut out);
    out.join(" ")
}

/// The free-text part of a search box string (what FTS5 / substring matching sees), with every
/// DSL operator stripped. Empty when the search is only operators.
pub fn search_free_text(search: &str) -> String {
    parse_search(search)
        .and_then(|p| p.text)
        .unwrap_or_default()
}

/// The ordering a query really uses: a `sort:` operator typed in the search box wins over the
/// toolbar sort.
/// Manual folder order is toolbar-only: the search box never overrides it (matching SQL).
pub fn effective_sort(query: &LiveQuery) -> (SortKey, SortDir) {
    if query.sort_key == SortKey::ManualFolderOrder {
        return (query.sort_key, query.sort_dir);
    }
    parse_search(&query.search)
        .and_then(|p| p.sort)
        .unwrap_or((query.sort_key, query.sort_dir))
}

/// True only when `query` needs the per-folder `item_folders.position` order that lives in
/// SQLite alone: manual order on a direct (non-recursive) folder view. Everywhere else SQL
/// orders manual-order queries by `created_at_ms`, which the catalog serves itself, so the
/// `Unsorted` smart view (manual order, no folder) stays fully in RAM.
pub fn needs_sql_manual_order(query: &LiveQuery) -> bool {
    query.sort_key == SortKey::ManualFolderOrder
        && query.folder.is_some()
        && !query.include_subfolders
}

/// The sidebar smart views that get an O(1) snapshot cache. `Recent` is `All` sorted by
/// `ModifiedAt` descending, so it is an `All` key rather than a kind of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SmartViewKind {
    All,
    Unsorted,
    Favorites,
    Untagged,
    Trash,
}

/// `(view, sort key, sort direction)` with manual order normalised to `CreatedAt` (the order
/// SQL and the catalog both give a folder-less manual-order query).
pub type SmartViewKey = (SmartViewKind, SortKey, SortDir);

/// The sort each smart view opens with (see `sidebar.rs`), pre-built when the catalog loads.
pub const DEFAULT_SMART_VIEW_KEYS: [SmartViewKey; 6] = [
    (SmartViewKind::All, SortKey::CreatedAt, SortDir::Desc),
    // Recent.
    (SmartViewKind::All, SortKey::ModifiedAt, SortDir::Desc),
    (SmartViewKind::Unsorted, SortKey::CreatedAt, SortDir::Desc),
    (SmartViewKind::Favorites, SortKey::CreatedAt, SortDir::Desc),
    (SmartViewKind::Untagged, SortKey::CreatedAt, SortDir::Desc),
    (SmartViewKind::Trash, SortKey::CreatedAt, SortDir::Desc),
];

/// Non-default smart-view sorts kept at once (sort cycling never evicts the defaults).
const MAX_EXTRA_SMART_VIEW_ENTRIES: usize = 6;
/// Total ids held by those non-default sorts.
const MAX_EXTRA_SMART_VIEW_IDS: usize = 3_000_000;
/// Recent folder / filter snapshots kept for instant back-and-forth switching.
const QUERY_CACHE_MAX_ENTRIES: usize = 16;
/// Total ids held by the recent-query cache (~8 bytes per id plus the lookup).
const QUERY_CACHE_MAX_IDS: usize = 3_000_000;
/// Upper bound on pre-allocated column vectors derived from `MAX(id)` so sparse rowids after
/// heavy deletions cannot over-allocate gigabytes up front (matches `phoenixd`'s strategy).
const MAX_CATALOG_PREALLOC_CAPACITY: usize = 4_000_000;

/// Clamps `SELECT COALESCE(MAX(id), 0) FROM items` to a safe pre-allocation capacity.
#[inline]
fn clamp_catalog_prealloc_capacity(max_id: i64) -> usize {
    usize::try_from(max_id)
        .unwrap_or(0)
        .min(MAX_CATALOG_PREALLOC_CAPACITY)
}

/// Which text column of an item an Action batch edits (for [`FastCatalog::apply_text_batch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextField {
    Name,
    Url,
    Note,
}

/// Pre-EXIF candidate cardinality computed in RAM by [`FastCatalog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExifCandidates {
    /// Narrower predicates already matched zero EXIF-capable images.
    Empty,
    /// At most `cap` narrowed EXIF-capable image ids survived all non-EXIF predicates.
    Narrow(Vec<u32>),
    /// More than `cap` images survived; query SQLite `item_exif` directly via its partial indexes.
    Wide(u64),
}

/// SQLite rowids are sparse after deletions.
#[derive(Debug, Default)]
pub struct FastCatalog {
    /// Dense `slot -> ItemId.0`.
    pub ids: Vec<u32>,
    /// Sorted `(item_id, slot)` lookup for O(log n) ID -> slot resolution.
    id_to_slot: Vec<(u32, u32)>,
    /// Pre-scaled `(width, height)` for justified/masonry layout.
    pub dims: Vec<(u16, u16)>,
    /// The true pixel size of the (rare) items whose longest side exceeds `u16::MAX`, where
    /// `dims` is scaled down: the width / height filters must see the real numbers.
    pub big_dims: HashMap<u32, (u32, u32)>,
    pub created_at_ms: Vec<i64>,
    pub modified_at_ms: Vec<i64>,
    pub size_bytes: Vec<u64>,
    pub rating: Vec<u8>,
    /// Lowercased item name for instant Name sort and short `< 3 char` substring search.
    pub name_lower: Vec<String>,
    /// Video / audio length in milliseconds per slot (`u32::MAX` = none), for the duration filter.
    pub duration_ms: Vec<u32>,
    /// Items with a non-empty source URL / annotation note (the has-URL / has-note filters).
    pub has_url: RoaringBitmap,
    pub has_note: RoaringBitmap,
    /// Lowercased non-empty folder descriptions for the search scope's `Folder description`.
    pub folder_descs: Vec<(FolderId, String)>,

    // Core bitmaps (dense slot space)
    pub active: RoaringBitmap,
    pub trashed: RoaringBitmap,
    pub favorites: RoaringBitmap,
    pub unseen: RoaringBitmap,
    pub untagged: RoaringBitmap,
    pub unsorted: RoaringBitmap,

    // Attribute bitmaps
    pub by_kind: HashMap<MediaKind, RoaringBitmap>,
    pub by_ext: HashMap<String, RoaringBitmap>,
    pub by_rating: [RoaringBitmap; 6],
    pub by_orientation: [RoaringBitmap; 3],
    pub by_color: [RoaringBitmap; 9],
    pub by_oklab_bin: HashMap<u8, RoaringBitmap>,

    // Relation bitmaps
    pub by_folder_direct: HashMap<FolderId, RoaringBitmap>,
    pub by_folder_recursive: HashMap<FolderId, RoaringBitmap>,
    pub folder_parents: HashMap<FolderId, FolderId>,
    /// Direct child folders ordered by `sort_order ASC, name COLLATE NOCASE ASC` (matching SQL BFS).
    pub folder_children: HashMap<FolderId, Vec<FolderId>>,
    /// Explicit pinned `cover_item_id` per folder (loaded from `folders.cover_item_id`).
    pub folder_cover_item: HashMap<FolderId, u32>,
    /// Lowercased folder names (`(FolderId, name_lower)`) for the search DSL's `folder:` operator.
    pub folder_names: Vec<(FolderId, String)>,
    pub by_tag: HashMap<TagId, RoaringBitmap>,
    /// Union of each tag's direct confirmed items (`by_tag`) and the recursive sets of all
    /// descendant tags, mirroring `by_folder_recursive`.
    pub by_tag_recursive: HashMap<TagId, RoaringBitmap>,
    pub tag_parents: HashMap<TagId, TagId>,
    pub tag_children: HashMap<TagId, Vec<TagId>>,
    pub by_suggested_tag: HashMap<TagId, RoaringBitmap>,
    /// Lowercased tag names (`(TagId, name_lower)`) for instant in-RAM short-query & operator
    /// search without falling back to SQLite `LIKE`.
    pub tag_names: Vec<(TagId, String)>,

    // Pre-sorted dense slot permutations (default direction)
    pub by_created_desc: Vec<u32>,
    pub by_modified_desc: Vec<u32>,
    pub by_size_desc: Vec<u32>,
    pub by_rating_desc: Vec<u32>,
    pub by_name_asc: Vec<u32>,

    /// Smart-view snapshots (`All`, `Recent`, `Unsorted`, `Favorites`, `Untagged`, `Trash`)
    /// keyed by view and sort, so opening any of them on a 1.5M-item library is one
    /// `Arc::clone`. Mutations drop only the views they can change.
    smart_view_snapshot_cache: Mutex<HashMap<SmartViewKey, Arc<QuerySnapshot>>>,
    /// Most-recent-first snapshots of other FTS-free queries (folders, filters, extra sorts).
    /// Cleared by every mutation.
    query_snapshot_cache: Mutex<VecDeque<(LiveQuery, Arc<QuerySnapshot>)>>,
}

impl FastCatalog {
    /// Builds a complete `FastCatalog` from an open read-only SQLite connection using four
    /// sequential table scans + parallel permutation sorting.
    pub fn build_from_conn(conn: &rusqlite::Connection) -> phoenix_core::Result<Self> {
        let storage_err = |e: rusqlite::Error| phoenix_core::PhoenixError::Storage(e.to_string());
        // Wrap all 4 sequential scans in one read-only DEFERRED transaction so SQLite WAL
        // guarantees a single consistent point-in-time snapshot across all tables.
        conn.execute_batch("BEGIN DEFERRED;").map_err(storage_err)?;
        let result = Self::build_from_conn_inner(conn);
        let _ = conn.execute_batch("COMMIT;");
        result
    }

    fn build_from_conn_inner(conn: &rusqlite::Connection) -> phoenix_core::Result<Self> {
        let storage_err = |e: rusqlite::Error| phoenix_core::PhoenixError::Storage(e.to_string());

        // O(1) rightmost-leaf PK seek instead of scanning `items` twice via `COUNT(*)`.
        let max_id: i64 = conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM items", [], |r| r.get(0))
            .unwrap_or(0);
        let est_count = clamp_catalog_prealloc_capacity(max_id);

        let mut cat = Self {
            ids: Vec::with_capacity(est_count),
            id_to_slot: Vec::with_capacity(est_count),
            dims: Vec::with_capacity(est_count),
            big_dims: HashMap::new(),
            created_at_ms: Vec::with_capacity(est_count),
            modified_at_ms: Vec::with_capacity(est_count),
            size_bytes: Vec::with_capacity(est_count),
            rating: Vec::with_capacity(est_count),
            name_lower: Vec::with_capacity(est_count),
            duration_ms: Vec::with_capacity(est_count),
            ..Self::default()
        };

        // 1. Sequential scan of `items` (single PK B-tree sweep).
        {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, ext, kind, size_bytes, width, height,
                            created_at_ms, modified_at_ms, rating, favourite, seen,
                            trashed_at_ms, tags_text, duration_ms,
                            (url IS NOT NULL AND url != ''),
                            (annotation IS NOT NULL AND annotation != '')
                     FROM items
                     ORDER BY id ASC",
                )
                .map_err(storage_err)?;
            let mut rows = stmt.query([]).map_err(storage_err)?;
            while let Some(r) = rows.next().map_err(storage_err)? {
                let slot = cat.ids.len() as u32;
                let id: u32 = r.get(0).map_err(storage_err)?;
                let name: String = r.get(1).map_err(storage_err)?;
                let ext: String = r.get(2).map_err(storage_err)?;
                let kind_str: String = r.get(3).map_err(storage_err)?;
                let size_bytes = r.get::<_, i64>(4).map_err(storage_err)?.max(0) as u64;
                let width = r
                    .get::<_, i64>(5)
                    .map_err(storage_err)?
                    .clamp(0, i64::from(u32::MAX)) as u32;
                let height = r
                    .get::<_, i64>(6)
                    .map_err(storage_err)?
                    .clamp(0, i64::from(u32::MAX)) as u32;
                let created_at_ms: i64 = r.get(7).map_err(storage_err)?;
                let modified_at_ms: i64 = r.get(8).map_err(storage_err)?;
                let rating =
                    clamp_rating(r.get::<_, i64>(9).map_err(storage_err)?.clamp(0, 5) as u8);
                let favorite = r.get::<_, i64>(10).map_err(storage_err)? != 0;
                let seen = r.get::<_, i64>(11).map_err(storage_err)? != 0;
                let trashed = r.get::<_, Option<i64>>(12).map_err(storage_err)?.is_some();
                let tags_text: String = r.get(13).unwrap_or_default();
                let duration = r
                    .get::<_, Option<i64>>(14)
                    .ok()
                    .flatten()
                    .map_or(u32::MAX, |ms| ms.clamp(0, i64::from(u32::MAX - 1)) as u32);
                let has_url = r.get::<_, i64>(15).unwrap_or(0) != 0;
                let has_note = r.get::<_, i64>(16).unwrap_or(0) != 0;

                cat.ids.push(id);
                cat.id_to_slot.push((id, slot));
                cat.dims.push(scale_dims(width, height));
                if width.max(height) > u32::from(u16::MAX) {
                    cat.big_dims.insert(slot, (width, height));
                }
                cat.created_at_ms.push(created_at_ms);
                cat.modified_at_ms.push(modified_at_ms);
                cat.size_bytes.push(size_bytes);
                cat.rating.push(rating);
                cat.name_lower.push(name.to_lowercase());
                cat.duration_ms.push(duration);
                if has_url {
                    cat.has_url.insert(slot);
                }
                if has_note {
                    cat.has_note.insert(slot);
                }

                if trashed {
                    cat.trashed.insert(slot);
                } else {
                    cat.active.insert(slot);
                }
                if favorite {
                    cat.favorites.insert(slot);
                }
                if !seen {
                    cat.unseen.insert(slot);
                }
                if tags_text.is_empty() {
                    cat.untagged.insert(slot);
                }
                let kind = MediaKind::from_str_or_other(&kind_str);
                cat.by_kind.entry(kind).or_default().insert(slot);
                let norm_ext = normalize_ext(&ext);
                if !norm_ext.is_empty() {
                    cat.by_ext.entry(norm_ext).or_default().insert(slot);
                }
                cat.by_rating[usize::from(rating)].insert(slot);
                if let Some(orient) = classify_orientation(width, height) {
                    cat.by_orientation[orient].insert(slot);
                }
            }
        }
        // Already sorted by `id ASC`, ensure invariant just in case.
        if !cat.id_to_slot.windows(2).all(|w| w[0].0 <= w[1].0) {
            cat.id_to_slot.sort_unstable_by_key(|&(id, _)| id);
        }

        // 2. Folder hierarchy + sequential scan of `item_folders`.
        let mut all_folders: Vec<(FolderId, Option<FolderId>)> = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT id, parent_id, cover_item_id, name, description FROM folders
                     ORDER BY sort_order ASC, name COLLATE NOCASE ASC",
                )
                .map_err(storage_err)?;
            let mut rows = stmt.query([]).map_err(storage_err)?;
            while let Some(r) = rows.next().map_err(storage_err)? {
                let fid = FolderId(r.get::<_, u32>(0).map_err(storage_err)?);
                let pid = r
                    .get::<_, Option<u32>>(1)
                    .map_err(storage_err)?
                    .map(FolderId);
                let cover_item = r.get::<_, Option<u32>>(2).map_err(storage_err)?;
                let name: String = r.get(3).unwrap_or_default();
                cat.folder_names.push((fid, name.to_lowercase()));
                if let Ok(Some(desc)) = r.get::<_, Option<String>>(4)
                    && !desc.trim().is_empty()
                {
                    cat.folder_descs.push((fid, desc.to_lowercase()));
                }
                if let Some(p) = pid {
                    cat.folder_parents.insert(fid, p);
                    cat.folder_children.entry(p).or_default().push(fid);
                }
                if let Some(cid) = cover_item {
                    cat.folder_cover_item.insert(fid, cid);
                }
                all_folders.push((fid, pid));
            }
        }
        let mut has_folder = RoaringBitmap::new();
        {
            let mut stmt = conn
                .prepare("SELECT item_id, folder_id FROM item_folders")
                .map_err(storage_err)?;
            let mut rows = stmt.query([]).map_err(storage_err)?;
            while let Some(r) = rows.next().map_err(storage_err)? {
                let item_id: u32 = r.get(0).map_err(storage_err)?;
                let folder_id = FolderId(r.get::<_, u32>(1).map_err(storage_err)?);
                if let Some(slot) = cat.slot_of(item_id) {
                    cat.by_folder_direct
                        .entry(folder_id)
                        .or_default()
                        .insert(slot);
                    has_folder.insert(slot);
                }
            }
        }
        // Unsorted = all items not in any folder.
        let mut all_slots = &cat.active | &cat.trashed;
        all_slots -= &has_folder;
        cat.unsorted = all_slots;
        cat.rebuild_recursive_folders(&all_folders);

        // 3. Sequential scan of `item_tags` + tag vocabulary names & hierarchy.
        let mut all_tags: Vec<(TagId, Option<TagId>)> = Vec::new();
        {
            if let Ok(mut stmt) = conn.prepare("SELECT id, name, parent_id FROM tags")
                && let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        TagId(r.get::<_, u32>(0)?),
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<u32>>(2)?.map(TagId),
                    ))
                })
            {
                for (tid, name, pid) in rows.flatten() {
                    cat.tag_names.push((tid, name.to_lowercase()));
                    if let Some(p) = pid {
                        cat.tag_parents.insert(tid, p);
                        cat.tag_children.entry(p).or_default().push(tid);
                    }
                    all_tags.push((tid, pid));
                }
            }
        }
        {
            let mut stmt = conn
                .prepare("SELECT item_id, tag_id, suggested FROM item_tags")
                .map_err(storage_err)?;
            let mut rows = stmt.query([]).map_err(storage_err)?;
            while let Some(r) = rows.next().map_err(storage_err)? {
                let item_id: u32 = r.get(0).map_err(storage_err)?;
                let tag_id = TagId(r.get::<_, u32>(1).map_err(storage_err)?);
                let suggested = r.get::<_, i64>(2).map_err(storage_err)? != 0;
                if let Some(slot) = cat.slot_of(item_id) {
                    if suggested {
                        cat.by_suggested_tag.entry(tag_id).or_default().insert(slot);
                    } else {
                        cat.by_tag.entry(tag_id).or_default().insert(slot);
                        // Ensure untagged stays exact even if `tags_text` drifted.
                        cat.untagged.remove(slot);
                    }
                }
            }
        }
        cat.rebuild_recursive_tags(&all_tags);

        // 4. Sequential scan of `item_palettes` — classify RGB directly into accurate perceptual
        //    color buckets + record exact OKLab bins!
        {
            let mut stmt = conn
                .prepare("SELECT item_id, rank, r, g, b, ratio, oklab_bin FROM item_palettes")
                .map_err(storage_err)?;
            let mut rows = stmt.query([]).map_err(storage_err)?;
            while let Some(r) = rows.next().map_err(storage_err)? {
                let item_id: u32 = r.get(0).map_err(storage_err)?;
                let rank: i64 = r.get(1).map_err(storage_err)?;
                let red = r.get::<_, i64>(2).map_err(storage_err)?.clamp(0, 255) as u8;
                let green = r.get::<_, i64>(3).map_err(storage_err)?.clamp(0, 255) as u8;
                let blue = r.get::<_, i64>(4).map_err(storage_err)?.clamp(0, 255) as u8;
                let raw_ratio: f64 = r.get(5).unwrap_or(0.0);
                let ratio = if raw_ratio > 1.0 {
                    raw_ratio / 100.0
                } else {
                    raw_ratio
                };
                let oklab_bin = r.get::<_, i64>(6).unwrap_or(0).clamp(0, 255) as u8;
                if let Some(slot) = cat.slot_of(item_id) {
                    // Always index the dominant swatch (rank 0) and any significant swatch (>= 10%).
                    if rank == 0 || ratio >= 0.10 {
                        if red == 0 && green == 0 && blue == 0 && oklab_bin != 0 {
                            for bucket in ColorFilterBucket::ALL {
                                if crate::library::bins_for_color(bucket).contains(&oklab_bin) {
                                    cat.by_color[color_bucket_index(bucket)].insert(slot);
                                }
                            }
                        } else {
                            let bucket = classify_rgb_color(red, green, blue);
                            cat.by_color[color_bucket_index(bucket)].insert(slot);
                        }
                        cat.by_oklab_bin.entry(oklab_bin).or_default().insert(slot);
                        // Also index true OKLab bin computed from RGB so inspector swatch clicks
                        // match even on Eagle-adopted DBs with old placeholder oklab_bin values.
                        // A placeholder swatch (black RGB, real stored bin) has no usable RGB.
                        let placeholder = red == 0 && green == 0 && blue == 0 && oklab_bin != 0;
                        let exact_bin = phoenix_media::palette::srgb_to_oklab_bin(red, green, blue);
                        if !placeholder && exact_bin != oklab_bin {
                            cat.by_oklab_bin.entry(exact_bin).or_default().insert(slot);
                        }
                    }
                }
            }
        }

        // 5. Build the 5 presorted slot permutations in parallel using rayon.
        cat.rebuild_permutations();

        Ok(cat)
    }

    /// Iterative bottom-up cycle-safe fold of recursive folder bitmaps over 54k+ folders.
    fn rebuild_recursive_folders(&mut self, folders: &[(FolderId, Option<FolderId>)]) {
        self.by_folder_recursive =
            phoenix_index::compute_recursive_bitmaps(folders, &self.by_folder_direct, false)
                .recursive;
    }

    /// Iterative bottom-up cycle-safe fold of recursive tag bitmaps (mirroring
    /// [`Self::rebuild_recursive_folders`]). Any corrupt cycle in `tags` is collapsed cleanly.
    fn rebuild_recursive_tags(&mut self, tags: &[(TagId, Option<TagId>)]) {
        self.by_tag_recursive =
            phoenix_index::compute_recursive_bitmaps(tags, &self.by_tag, false).recursive;
    }

    fn rebuild_permutations(&mut self) {
        let n = self.ids.len();
        let base: Vec<u32> = (0..n as u32).collect();
        let ids = &self.ids;
        let created = &self.created_at_ms;
        let modified = &self.modified_at_ms;
        let size = &self.size_bytes;
        let rating = &self.rating;
        let names = &self.name_lower;

        let mut p_created = base.clone();
        let mut p_modified = base.clone();
        let mut p_size = base.clone();
        let mut p_rating = base.clone();
        let mut p_name = base;

        rayon::join(
            || {
                rayon::join(
                    || {
                        p_created.par_sort_unstable_by(|&a, &b| {
                            created[b as usize]
                                .cmp(&created[a as usize])
                                .then_with(|| ids[b as usize].cmp(&ids[a as usize]))
                        });
                    },
                    || {
                        p_modified.par_sort_unstable_by(|&a, &b| {
                            modified[b as usize]
                                .cmp(&modified[a as usize])
                                .then_with(|| ids[b as usize].cmp(&ids[a as usize]))
                        });
                    },
                );
            },
            || {
                rayon::join(
                    || {
                        p_size.par_sort_unstable_by(|&a, &b| {
                            size[b as usize]
                                .cmp(&size[a as usize])
                                .then_with(|| ids[b as usize].cmp(&ids[a as usize]))
                        });
                    },
                    || {
                        rayon::join(
                            || {
                                p_rating.par_sort_unstable_by(|&a, &b| {
                                    rating[b as usize]
                                        .cmp(&rating[a as usize])
                                        .then_with(|| created[b as usize].cmp(&created[a as usize]))
                                        .then_with(|| ids[b as usize].cmp(&ids[a as usize]))
                                });
                            },
                            || {
                                p_name.par_sort_unstable_by(|&a, &b| {
                                    names[a as usize]
                                        .cmp(&names[b as usize])
                                        .then_with(|| ids[a as usize].cmp(&ids[b as usize]))
                                });
                            },
                        );
                    },
                );
            },
        );

        self.by_created_desc = p_created;
        self.by_modified_desc = p_modified;
        self.by_size_desc = p_size;
        self.by_rating_desc = p_rating;
        self.by_name_asc = p_name;
    }

    /// Returns active item slots excluding any item filed in `excluded_folders` (or their
    /// descendants).
    pub fn visible_active(
        &self,
        excluded_folders: &[FolderId],
    ) -> std::borrow::Cow<'_, RoaringBitmap> {
        if excluded_folders.is_empty() {
            return std::borrow::Cow::Borrowed(&self.active);
        }
        let mut visible = self.active.clone();
        for fid in excluded_folders {
            if let Some(bm) = self.by_folder_recursive.get(fid) {
                visible -= bm;
            }
            if let Some(bm) = self.by_folder_direct.get(fid) {
                visible -= bm;
            }
        }
        std::borrow::Cow::Owned(visible)
    }

    fn visible_trashed(
        &self,
        excluded_folders: &[FolderId],
    ) -> std::borrow::Cow<'_, RoaringBitmap> {
        if excluded_folders.is_empty() {
            return std::borrow::Cow::Borrowed(&self.trashed);
        }
        let mut visible = self.trashed.clone();
        for fid in excluded_folders {
            if let Some(bm) = self.by_folder_recursive.get(fid) {
                visible -= bm;
            }
            if let Some(bm) = self.by_folder_direct.get(fid) {
                visible -= bm;
            }
        }
        std::borrow::Cow::Owned(visible)
    }

    /// Returns `true` when `id` is known to belong to any folder in `folders` (or its
    /// descendants).
    pub fn is_item_in_folders(&self, id: ItemId, folders: &[FolderId]) -> bool {
        if folders.is_empty() {
            return false;
        }
        let Some(slot) = self.slot_of(id.0) else {
            return false;
        };
        folders.iter().any(|fid| {
            self.by_folder_recursive
                .get(fid)
                .is_some_and(|bm| bm.contains(slot))
                || self
                    .by_folder_direct
                    .get(fid)
                    .is_some_and(|bm| bm.contains(slot))
        })
    }

    /// A random live photo (`Image` or `AnimatedImage`, never trashed and never inside
    /// `excluded_folders`) from the bitmaps alone. A few random slots are tried first; if they
    /// miss, the photo ∩ visible set is indexed.
    pub fn random_live_image(&self, seed: u64, excluded_folders: &[FolderId]) -> Option<ItemId> {
        let images: Vec<&RoaringBitmap> = [MediaKind::Image, MediaKind::AnimatedImage]
            .iter()
            .filter_map(|kind| self.by_kind.get(kind))
            .collect();
        let visible = self.visible_active(excluded_folders);
        let is_live_image =
            |slot: u32| visible.contains(slot) && images.iter().any(|bitmap| bitmap.contains(slot));
        let slots = self.ids.len() as u64;
        if slots == 0 || images.is_empty() || visible.is_empty() {
            return None;
        }
        // xorshift64: cheap, and consecutive clock seeds do not walk the library in order.
        let mut x = seed | 1;
        for _ in 0..32 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let slot = (x % slots) as u32;
            if is_live_image(slot) {
                return self.ids.get(slot as usize).copied().map(ItemId);
            }
        }
        let mut live = RoaringBitmap::new();
        for bitmap in &images {
            live |= *bitmap;
        }
        live &= visible.as_ref();
        let n = live.len();
        if n == 0 {
            return None;
        }
        let slot = live.select((x % n) as u32)?;
        self.ids.get(slot as usize).copied().map(ItemId)
    }

    #[inline]
    pub fn slot_of(&self, item_id: u32) -> Option<u32> {
        let idx = self.id_to_slot.partition_point(|&(id, _)| id < item_id);
        let &(found, slot) = self.id_to_slot.get(idx)?;
        (found == item_id).then_some(slot)
    }

    /// Evaluates every filter predicate in `query` into a dense-slot [`RoaringBitmap`].
    ///
    /// For `query.search` of length >= 3, pass `fts_ids` (matching item IDs from SQLite FTS5)
    /// so full-text search over annotation/url/tags/name stays exact while still intersecting in
    /// microseconds. Short queries (`< 3` chars) match directly against `name_lower` in RAM.
    pub fn evaluate_filter(
        &self,
        query: &LiveQuery,
        fts_item_ids: Option<&[u32]>,
    ) -> RoaringBitmap {
        let mut matched = if query.trash_view {
            self.trashed.clone()
        } else {
            self.active.clone()
        };

        // Folder scope
        if !query.trash_view
            && let Some(folder_id) = query.folder
        {
            let map = if query.include_subfolders {
                &self.by_folder_recursive
            } else {
                &self.by_folder_direct
            };
            match map.get(&folder_id) {
                Some(bm) => matched &= bm,
                None => return RoaringBitmap::new(),
            }
        }

        if query.unsorted_only {
            matched &= &self.unsorted;
        }
        if query.untagged_only {
            matched &= &self.untagged;
        }
        if query.filter.favourite_only {
            matched &= &self.favorites;
        }
        if query.filter.unseen_only {
            matched &= &self.unseen;
        }
        if let Some(min_rating) = query.filter.min_rating
            && min_rating > 0
        {
            let mut r_bm = RoaringBitmap::new();
            for bm in self.by_rating.iter().skip(usize::from(min_rating).min(5)) {
                r_bm |= bm;
            }
            matched &= &r_bm;
        }

        // Media kinds
        if !query.filter.kinds.is_empty() {
            let mut k_bm = RoaringBitmap::new();
            for kind in &query.filter.kinds {
                if let Some(bm) = self.by_kind.get(kind) {
                    k_bm |= bm;
                }
            }
            matched &= &k_bm;
        }

        // Extensions (normalize + handle jpg/jpeg equivalence!)
        if !query.filter.extensions.is_empty() {
            matched &= &self.ext_bitmap(&query.filter.extensions);
        }

        // Tags
        for pred in &query.filter.tags {
            let recursive_tag = |tid: &TagId| {
                self.by_tag_recursive
                    .get(tid)
                    .or_else(|| self.by_tag.get(tid))
            };
            match pred {
                TagPredicate::Has(tid) => match recursive_tag(tid) {
                    Some(bm) => matched &= bm,
                    None => return RoaringBitmap::new(),
                },
                TagPredicate::Not(tid) => {
                    if let Some(bm) = recursive_tag(tid) {
                        matched -= bm;
                    }
                }
                TagPredicate::AnyOf(tids) => {
                    if !tids.is_empty() {
                        let mut t_bm = RoaringBitmap::new();
                        for tid in tids {
                            if let Some(bm) = recursive_tag(tid) {
                                t_bm |= bm;
                            }
                        }
                        matched &= &t_bm;
                    }
                }
                TagPredicate::AllOf(tids) => {
                    for tid in tids {
                        match recursive_tag(tid) {
                            Some(bm) => matched &= bm,
                            None => return RoaringBitmap::new(),
                        }
                    }
                }
                TagPredicate::HasExact(tid) => match self.by_tag.get(tid) {
                    Some(bm) => matched &= bm,
                    None => return RoaringBitmap::new(),
                },
                TagPredicate::NotExact(tid) => {
                    if let Some(bm) = self.by_tag.get(tid) {
                        matched -= bm;
                    }
                }
                TagPredicate::Untagged => {
                    matched &= &self.untagged;
                }
            }
        }

        // Color bucket (exact RGB-derived bitmap!)
        if let Some(color) = query.color {
            matched &= &self.by_color[color_bucket_index(color)];
        }
        // Inspector exact OKLab bins (when user clicks a palette swatch directly)
        if !query.filter.oklab_bins.is_empty() {
            let mut bin_bm = RoaringBitmap::new();
            for bin in &query.filter.oklab_bins {
                if let Some(bm) = self.by_oklab_bin.get(bin) {
                    bin_bm |= bm;
                }
            }
            matched &= &bin_bm;
        }

        // Orientation
        if let Some(orient) = query.orientation {
            matched &= &self.by_orientation[orientation_index(orient)];
        }

        // Beyond-`Filter` predicates: date, size, resolution, duration, ratio, notes / URL,
        // custom colour, folder picks, exact ratings and an image-search result set.
        if query.extra.has_predicates() {
            self.apply_extra(&mut matched, &query.extra);
            if matched.is_empty() {
                return matched;
            }
        }

        // Search box: structured DSL operators (`tag:`, `-#`, `ext:`, `rating:`, `is:`,
        // `has:gps`, `bbox:` …) first, then only the residual free text goes to FTS5 / substring
        // matching.
        let dsl = parse_search(&query.search);
        if let Some(dsl) = &dsl {
            self.apply_dsl(&mut matched, dsl);
            if matched.is_empty() {
                return matched;
            }
        }
        // Apply EXIF/GPS hits when either `extra.exif` or DSL GPS operators are active (even when
        // `extra.has_predicates()` was false because the GPS filter came solely from `query.search`).
        if crate::filters::effective_exif_from_parts(&query.extra.exif, dsl.as_ref()).is_active() {
            self.apply_exif_hits(&mut matched, &query.extra.hits.exif);
            if matched.is_empty() {
                return matched;
            }
        }
        let q = dsl
            .as_ref()
            .and_then(|d| d.text.as_deref())
            .unwrap_or("")
            .trim();
        if !q.is_empty() && query.extra.semantic.is_none() {
            self.apply_text(&mut matched, q, &query.extra.scope, fts_item_ids);
        }

        matched
    }

    /// Evaluates every non-EXIF predicate of `query` (view, folder, tag, search, kind, rating,
    /// color, shape, ranges, URL/note, and locked `excluded_folders`) and intersects with
    /// EXIF-capable images so EXIF resolution never scans unrelated items.
    pub fn matched_exif_candidates_capped(
        &self,
        query: &LiveQuery,
        fts_item_ids: Option<&[u32]>,
        cap: usize,
    ) -> ExifCandidates {
        let Some(images) = self.by_kind.get(&MediaKind::Image) else {
            return ExifCandidates::Empty;
        };
        let mut pre_exif = query.clone();
        pre_exif.extra.exif = crate::filters::ExifFilter::default();
        pre_exif.extra.hits.exif = None;
        // Strip GPS DSL tokens from the pre-EXIF candidate evaluation so `evaluate_filter` does
        // not short-circuit on missing `hits.exif` before we resolve EXIF/GPS candidates.
        if crate::fast_catalog::parse_search(&pre_exif.search)
            .is_some_and(|d| d.has_gps.is_some() || d.gps_bbox.is_some())
        {
            pre_exif.search = strip_gps_dsl_tokens(&pre_exif.search);
        }
        let mut matched = self.evaluate_filter(&pre_exif, fts_item_ids);
        matched &= images;
        if matched.is_empty() {
            return ExifCandidates::Empty;
        }
        let mut exif_exts = RoaringBitmap::new();
        for ext in [
            "jpg", "jpeg", "jpe", "webp", "tif", "tiff", "png", "heic", "heif", "avif",
        ]
        .into_iter()
        .chain(phoenix_core::ingest::RAW_EXTENSIONS.iter().copied())
        {
            if let Some(bm) = self.by_ext.get(ext) {
                exif_exts |= bm;
            }
        }
        matched &= &exif_exts;
        let count = matched.len();
        if count == 0 {
            return ExifCandidates::Empty;
        }
        if count > cap as u64 {
            return ExifCandidates::Wide(count);
        }
        let mut ids = Vec::with_capacity(count as usize);
        for slot in matched.iter() {
            ids.push(self.ids[slot as usize]);
        }
        ids.sort_unstable();
        ExifCandidates::Narrow(ids)
    }

    /// Union of the extension bitmaps for `exts` (normalized; `jpg` and `jpeg` are one format).
    fn ext_bitmap(&self, exts: &[String]) -> RoaringBitmap {
        let mut e_bm = RoaringBitmap::new();
        for raw in exts {
            let norm = normalize_ext(raw);
            if let Some(bm) = self.by_ext.get(&norm) {
                e_bm |= bm;
            }
            let twin = match norm.as_str() {
                "jpg" => Some("jpeg"),
                "jpeg" => Some("jpg"),
                _ => None,
            };
            if let Some(bm) = twin.and_then(|t| self.by_ext.get(t)) {
                e_bm |= bm;
            }
        }
        e_bm
    }

    /// Items carrying any tag named `name` (case-insensitive exact match), optionally expanding
    /// to descendant tags. `None` when no tag has that name.
    fn tag_bitmap_named(&self, name: &str, recursive: bool) -> Option<RoaringBitmap> {
        let needle = name.to_lowercase();
        let mut found = false;
        let mut bm = RoaringBitmap::new();
        for (tid, tname) in &self.tag_names {
            if *tname == needle {
                found = true;
                let source = if recursive {
                    self.by_tag_recursive
                        .get(tid)
                        .or_else(|| self.by_tag.get(tid))
                } else {
                    self.by_tag.get(tid)
                };
                if let Some(tbm) = source {
                    bm |= tbm;
                }
            }
        }
        found.then_some(bm)
    }

    /// Narrows `matched` by every structured operator of a parsed search string. Unknown
    /// `tag:` / `folder:` names match nothing; unknown `-tag:` names exclude nothing.
    fn apply_dsl(&self, matched: &mut RoaringBitmap, dsl: &ParsedQuery) {
        if dsl.panoramic {
            *matched &= &self.by_orientation[1];
            *matched = RoaringBitmap::from_sorted_iter(matched.iter().filter(|&slot| {
                let (w, h) = self.big_dims.get(&slot).copied().unwrap_or_else(|| {
                    let (dw, dh) = self.dims[slot as usize];
                    (u32::from(dw), u32::from(dh))
                });
                phoenix_core::query::is_panoramic(w, h)
            }))
            .unwrap_or_default();
        } else if let Some(shape) = dsl.shape {
            use phoenix_core::query::Shape;
            let index = match shape {
                Shape::Portrait => 0,
                Shape::Landscape => 1,
                Shape::Square => 2,
            };
            *matched &= &self.by_orientation[index];
        }
        let after = dsl.effective_after_ms();
        if after.is_some() || dsl.before_ms.is_some() {
            *matched = RoaringBitmap::from_sorted_iter(matched.iter().filter(|slot| {
                let ms = self.created_at_ms[*slot as usize];
                after.is_none_or(|v| ms >= v) && dsl.before_ms.is_none_or(|v| ms < v)
            }))
            .unwrap_or_default();
        }
        for name in &dsl.include_tags {
            match self.tag_bitmap_named(name, true) {
                Some(bm) => *matched &= &bm,
                None => matched.clear(),
            }
        }
        for name in &dsl.exclude_tags {
            if let Some(bm) = self.tag_bitmap_named(name, true) {
                *matched -= &bm;
            }
        }
        for name in &dsl.exact_include_tags {
            match self.tag_bitmap_named(name, false) {
                Some(bm) => *matched &= &bm,
                None => matched.clear(),
            }
        }
        for name in &dsl.exact_exclude_tags {
            if let Some(bm) = self.tag_bitmap_named(name, false) {
                *matched -= &bm;
            }
        }
        if !dsl.extensions.is_empty() {
            *matched &= &self.ext_bitmap(&dsl.extensions);
        }
        if !dsl.kinds.is_empty() {
            let mut k_bm = RoaringBitmap::new();
            for kind in &dsl.kinds {
                if let Some(bm) = self.by_kind.get(kind) {
                    k_bm |= bm;
                }
            }
            *matched &= &k_bm;
        }
        if dsl.min_rating.is_some() || dsl.max_rating.is_some() {
            let lo = usize::from(dsl.min_rating.unwrap_or(0));
            let hi = usize::from(dsl.max_rating.unwrap_or(5)).min(5);
            let mut r_bm = RoaringBitmap::new();
            for bm in self.by_rating.iter().take(hi + 1).skip(lo) {
                r_bm |= bm;
            }
            *matched &= &r_bm;
        }
        if dsl.favourite_only {
            *matched &= &self.favorites;
        }
        if dsl.unseen_only {
            *matched &= &self.unseen;
        }
        if dsl.untagged_only {
            *matched &= &self.untagged;
        }
        if dsl.unsorted_only {
            *matched &= &self.unsorted;
        }
        if let Some(folder) = &dsl.folder {
            let needle = folder.to_lowercase();
            let mut f_bm = RoaringBitmap::new();
            for (fid, fname) in &self.folder_names {
                if *fname == needle
                    && let Some(bm) = self.by_folder_recursive.get(fid)
                {
                    f_bm |= bm;
                }
            }
            *matched &= &f_bm;
        }
    }

    /// The smart view `query` shows, or `None` for anything else (a folder, an extra filter,
    /// search text, a random shuffle or several smart flags at once). Only these exact shapes
    /// share a cache entry, so a cached snapshot is always the full answer for its key.
    pub fn smart_view_key(query: &LiveQuery) -> Option<SmartViewKey> {
        let plain = query.folder.is_none()
            && query.orientation.is_none()
            && query.color.is_none()
            && query.search.trim().is_empty()
            && !query.filter.unseen_only
            && query.filter.min_rating.is_none_or(|r| r == 0)
            && query.filter.kinds.is_empty()
            && query.filter.extensions.is_empty()
            && query.filter.tags.is_empty()
            && query.filter.oklab_bins.is_empty()
            && !query.extra.has_predicates();
        if !plain {
            return None;
        }
        let sort_key = match query.sort_key {
            SortKey::Random(_) => return None,
            SortKey::ManualFolderOrder => SortKey::CreatedAt,
            key => key,
        };
        let flags = (
            query.trash_view,
            query.unsorted_only,
            query.untagged_only,
            query.filter.favourite_only,
        );
        let kind = match flags {
            (false, false, false, false) => SmartViewKind::All,
            (true, false, false, false) => SmartViewKind::Trash,
            (false, true, false, false) => SmartViewKind::Unsorted,
            (false, false, true, false) => SmartViewKind::Untagged,
            (false, false, false, true) => SmartViewKind::Favorites,
            _ => return None,
        };
        Some((kind, sort_key, query.sort_dir))
    }

    /// The canonical query for a smart-view key (what the sidebar builds for that view).
    pub fn smart_view_query(key: SmartViewKey) -> LiveQuery {
        let (kind, sort_key, sort_dir) = key;
        LiveQuery {
            folder: None,
            search: String::new(),
            filter: phoenix_core::Filter {
                favourite_only: kind == SmartViewKind::Favorites,
                ..phoenix_core::Filter::default()
            },
            include_subfolders: true,
            orientation: None,
            color: None,
            untagged_only: kind == SmartViewKind::Untagged,
            unsorted_only: kind == SmartViewKind::Unsorted,
            trash_view: kind == SmartViewKind::Trash,
            sort_key,
            sort_dir,
            extra: Default::default(),
        }
    }

    /// The cached snapshot for `query` (smart view or recent query), if any. O(1) for smart
    /// views, a ≤ 16-entry scan for the rest.
    fn cached_snapshot(&self, query: &LiveQuery) -> Option<Arc<QuerySnapshot>> {
        if let Some(key) = Self::smart_view_key(query) {
            return self
                .smart_view_snapshot_cache
                .lock()
                .ok()?
                .get(&key)
                .map(Arc::clone);
        }
        if matches!(query.sort_key, SortKey::Random(_))
            || crate::filters::effective_exif_filter(&query.extra, &query.search).is_active()
        {
            return None;
        }
        let mut cache = self.query_snapshot_cache.lock().ok()?;
        let at = cache.iter().position(|(q, _)| q == query)?;
        let entry = cache.remove(at)?;
        let snap = Arc::clone(&entry.1);
        cache.push_front(entry);
        Some(snap)
    }

    /// Remembers `snap` as the answer to the FTS-free `query`.
    fn store_snapshot(&self, query: &LiveQuery, snap: &Arc<QuerySnapshot>) {
        if let Some(key) = Self::smart_view_key(query) {
            if let Ok(mut cache) = self.smart_view_snapshot_cache.lock() {
                Self::insert_smart_view(&mut cache, key, snap);
            }
            return;
        }
        if matches!(query.sort_key, SortKey::Random(_))
            || snap.len() > QUERY_CACHE_MAX_IDS
            || crate::filters::effective_exif_filter(&query.extra, &query.search).is_active()
        {
            return;
        }
        let Ok(mut cache) = self.query_snapshot_cache.lock() else {
            return;
        };
        cache.retain(|(q, _)| q != query);
        cache.push_front((query.clone(), Arc::clone(snap)));
        let mut total = 0usize;
        let mut keep = 0usize;
        for (_, s) in cache.iter() {
            if keep >= QUERY_CACHE_MAX_ENTRIES || total + s.len() > QUERY_CACHE_MAX_IDS {
                break;
            }
            total += s.len();
            keep += 1;
        }
        cache.truncate(keep);
    }

    fn insert_smart_view(
        cache: &mut HashMap<SmartViewKey, Arc<QuerySnapshot>>,
        key: SmartViewKey,
        snap: &Arc<QuerySnapshot>,
    ) {
        if !DEFAULT_SMART_VIEW_KEYS.contains(&key) {
            cache.remove(&key);
            let (count, ids) = cache
                .iter()
                .filter(|(k, _)| !DEFAULT_SMART_VIEW_KEYS.contains(k))
                .fold((0usize, 0usize), |(n, ids), (_, s)| (n + 1, ids + s.len()));
            if count >= MAX_EXTRA_SMART_VIEW_ENTRIES || ids + snap.len() > MAX_EXTRA_SMART_VIEW_IDS
            {
                cache.retain(|k, _| DEFAULT_SMART_VIEW_KEYS.contains(k));
            }
        }
        cache.insert(key, Arc::clone(snap));
    }

    /// Drops the cached snapshots of `kinds` (every sort) plus every recent-query snapshot.
    fn invalidate_views(&self, kinds: &[SmartViewKind]) {
        if let Ok(mut cache) = self.smart_view_snapshot_cache.lock() {
            cache.retain(|(kind, _, _), _| !kinds.contains(kind));
        }
        self.invalidate_recent_queries();
    }

    /// Drops cached smart-view snapshots ordered by any key in `keys`, plus every recent-query
    /// snapshot (whose predicates or sort may depend on the mutated column).
    fn invalidate_sort_keys(&self, keys: &[SortKey]) {
        if let Ok(mut cache) = self.smart_view_snapshot_cache.lock() {
            cache.retain(|(_, sort_key, _), _| !keys.contains(sort_key));
        }
        self.invalidate_recent_queries();
    }

    /// Drops every recent folder / filter snapshot (smart views stay).
    pub(crate) fn invalidate_recent_queries(&self) {
        if let Ok(mut cache) = self.query_snapshot_cache.lock() {
            cache.clear();
        }
    }

    fn clear_snapshot_cache(&self) {
        if let Ok(mut cache) = self.smart_view_snapshot_cache.lock() {
            cache.clear();
        }
        self.invalidate_recent_queries();
    }

    /// True when `key` is cached (tests and the re-warm job).
    pub fn has_cached_smart_view(&self, key: SmartViewKey) -> bool {
        self.smart_view_snapshot_cache
            .lock()
            .is_ok_and(|cache| cache.contains_key(&key))
    }

    /// Builds every missing [`DEFAULT_SMART_VIEW_KEYS`] snapshot in parallel and caches it.
    /// Returns the snapshots it built WITHOUT their id lookups: the caller builds those with
    /// [`QuerySnapshot::ensure_lookup`] after releasing any catalog lock (sorting 1.5M pairs
    /// must never hold up a UI-thread writer). Cheap no-op when everything is already warm.
    pub fn prewarm_smart_views(&self) -> Vec<Arc<QuerySnapshot>> {
        let missing: Vec<SmartViewKey> = DEFAULT_SMART_VIEW_KEYS
            .iter()
            .copied()
            .filter(|&key| !self.has_cached_smart_view(key))
            .collect();
        if missing.is_empty() {
            return Vec::new();
        }
        let built: Vec<(SmartViewKey, Arc<QuerySnapshot>)> = missing
            .par_iter()
            .map(|&key| {
                let query = Self::smart_view_query(key);
                (key, Arc::new(self.build_snapshot(&query, None)))
            })
            .collect();
        let mut inserted = Vec::with_capacity(built.len());
        if let Ok(mut cache) = self.smart_view_snapshot_cache.lock() {
            for (key, snap) in built {
                // A concurrent query may have cached the same key first; keep that one and only
                // return snapshots we actually installed so discarded ones aren't sorted.
                if let std::collections::hash_map::Entry::Vacant(slot) = cache.entry(key) {
                    slot.insert(Arc::clone(&snap));
                    inserted.push(snap);
                }
            }
        }
        inserted
    }

    /// How many items `query` matches (FTS-free), without ordering them or building (or caching)
    /// a snapshot: what a count needs, for the time of the filter only.
    pub fn count_matches(&self, query: &LiveQuery) -> u32 {
        self.evaluate_filter(query, None).len() as u32
    }

    /// Executes `query` completely in memory and returns a shared [`Arc<QuerySnapshot>`].
    /// Smart views and recently seen FTS-free queries return their cached snapshot in O(1).
    /// Runs on the query worker, so a fresh snapshot gets its id lookup here.
    pub fn query_snapshot_arc(
        &self,
        query: &LiveQuery,
        fts_item_ids: Option<&[u32]>,
    ) -> Arc<QuerySnapshot> {
        let cacheable = fts_item_ids.is_none()
            && query.extra.semantic.is_none()
            && search_free_text(&query.search).trim().chars().count() < 3;
        if cacheable && let Some(hit) = self.cached_snapshot(query) {
            hit.ensure_lookup();
            return hit;
        }
        let snap = Arc::new(self.build_snapshot(query, fts_item_ids).with_lookup());
        if cacheable {
            self.store_snapshot(query, &snap);
        }
        snap
    }

    /// Executes `query` completely in memory and returns a sorted [`QuerySnapshot`] ready for
    /// layout & hydration (with its id lookup built).
    pub fn query_snapshot(&self, query: &LiveQuery, fts_item_ids: Option<&[u32]>) -> QuerySnapshot {
        self.build_snapshot(query, fts_item_ids).with_lookup()
    }

    /// Filters and orders `query` into a snapshot; the id lookup stays lazy.
    fn build_snapshot(&self, query: &LiveQuery, fts_item_ids: Option<&[u32]>) -> QuerySnapshot {
        let matched = self.evaluate_filter(query, fts_item_ids);
        self.snapshot_of(&matched, query)
    }

    fn snapshot_of(&self, matched: &RoaringBitmap, query: &LiveQuery) -> QuerySnapshot {
        if matched.is_empty() {
            return QuerySnapshot::empty();
        }
        let (sort_key, sort_dir) = effective_sort(query);
        let ordered_slots = match query
            .extra
            .similar
            .as_ref()
            .or(query.extra.semantic.as_ref())
        {
            // An image search or Visual meaning query shows its results best match first, whatever the toolbar sort says.
            Some(similar) => self.similar_slots(matched, &similar.ids, None),
            None => self.order_slots(matched, sort_key, sort_dir, None),
        };
        let mut ids = Vec::with_capacity(ordered_slots.len());
        let mut dims = Vec::with_capacity(ordered_slots.len());
        for slot in ordered_slots {
            let s = slot as usize;
            ids.push(self.ids[s]);
            dims.push(self.dims[s]);
        }
        QuerySnapshot::new(ids, dims)
    }

    /// Bounded-latency synchronous query for the UI thread. Returns `Some` when `query` is
    /// cached (any smart view or a recent FTS-free query: one `Arc::clone`, whatever its size)
    /// or matches `<= max_sync_items` items. A fresh snapshot is returned WITHOUT sorting its
    /// id lookup here: that runs on the rayon pool ([`prewarm_lookup_bg`]) so frame 0 only pays
    /// for the filter and the ordered copy of ids and dims.
    pub fn try_query_snapshot_sync(
        &self,
        query: &LiveQuery,
        max_sync_items: usize,
    ) -> Option<Arc<QuerySnapshot>> {
        if let Some(hit) = self.cached_snapshot(query) {
            // Its lookup was started (or built) when it was cached.
            return Some(hit);
        }
        let matched = self.evaluate_filter(query, None);
        if matched.len() as usize > max_sync_items {
            return None;
        }
        let snap = Arc::new(self.snapshot_of(&matched, query));
        prewarm_lookup_bg(&snap);
        self.store_snapshot(query, &snap);
        Some(snap)
    }

    /// Returns up to `max_candidates` active cover item IDs for `fid` completely in RAM
    /// (< 2 µs, zero SQLite queries) using the exact same breadth-first order as SQL
    /// `find_cover_rows`: pinned `cover_item_id` first, then up to 3 direct active items in
    /// ascending `id` order, then child folders breadth-first (ordered by `sort_order, name`).
    #[cfg(test)]
    pub fn cover_candidate_ids(&self, fid: FolderId, max_candidates: usize) -> Vec<u32> {
        self.cover_candidate_ids_excluding(fid, max_candidates, &[])
    }

    /// Same as [`Self::cover_candidate_ids`], never traversing into `excluded_folders` and never
    /// picking an item that belongs to any folder in `excluded_folders`.
    pub fn cover_candidate_ids_excluding(
        &self,
        fid: FolderId,
        max_candidates: usize,
        excluded_folders: &[FolderId],
    ) -> Vec<u32> {
        self.cover_candidate_ids_excluding_per_folder(fid, max_candidates, 3, excluded_folders)
    }

    /// Like [`Self::cover_candidate_ids_excluding`], allowing callers such as folder scrubbing to
    /// sample more than 3 direct items from a single folder before descending.
    pub fn cover_candidate_ids_excluding_per_folder(
        &self,
        fid: FolderId,
        max_candidates: usize,
        per_folder_limit: usize,
        excluded_folders: &[FolderId],
    ) -> Vec<u32> {
        const MAX_VISITED: usize = 64;
        let mut out = Vec::with_capacity(max_candidates);
        if max_candidates == 0 || per_folder_limit == 0 || excluded_folders.contains(&fid) {
            return out;
        }
        let visible = self.visible_active(excluded_folders);
        let mut queue = std::collections::VecDeque::from([fid]);
        let mut visited = HashSet::new();
        while let Some(cur) = queue.pop_front() {
            if excluded_folders.contains(&cur)
                || !visited.insert(cur)
                || visited.len() > MAX_VISITED
            {
                continue;
            }
            if let Some(&cid) = self.folder_cover_item.get(&cur)
                && let Some(slot) = self.slot_of(cid)
                && visible.contains(slot)
                && !out.contains(&cid)
            {
                out.push(cid);
                if out.len() >= max_candidates {
                    return out;
                }
            }
            if let Some(direct) = self.by_folder_direct.get(&cur) {
                let mut taken = 0usize;
                for slot in direct.iter() {
                    if !visible.contains(slot) {
                        continue;
                    }
                    let id = self.ids[slot as usize];
                    if !out.contains(&id) {
                        out.push(id);
                        if out.len() >= max_candidates {
                            return out;
                        }
                    }
                    taken += 1;
                    if taken >= per_folder_limit {
                        break;
                    }
                }
            }
            if let Some(children) = self.folder_children.get(&cur) {
                for &child in children {
                    if !excluded_folders.contains(&child) {
                        queue.push_back(child);
                    }
                }
            }
        }
        out
    }

    /// Verifies that a cached `(fid, item_id)` cover entry is still valid: `item_id` must be
    /// active, match any active pinned cover (even if that pinned item was moved out of `fid`,
    /// matching `cover_candidate_ids` and SQL `find_cover_rows`), or otherwise belong to `fid`
    /// (direct or descendant), rejecting `fid` if it is in `excluded_folders` or `item_id` if it
    /// belongs to any folder in `excluded_folders`.
    pub fn is_cover_item_valid_excluding(
        &self,
        fid: FolderId,
        item_id: ItemId,
        excluded_folders: &[FolderId],
    ) -> bool {
        if excluded_folders.contains(&fid) {
            return false;
        }
        let Some(slot) = self.slot_of(item_id.0) else {
            return false;
        };
        if !self.active.contains(slot) || self.is_item_in_folders(item_id, excluded_folders) {
            return false;
        }
        if let Some(&pinned) = self.folder_cover_item.get(&fid)
            && let Some(pslot) = self.slot_of(pinned)
            && self.active.contains(pslot)
            && !self.is_item_in_folders(ItemId(pinned), excluded_folders)
        {
            return pinned == item_id.0;
        }
        self.by_folder_recursive
            .get(&fid)
            .is_some_and(|bm| bm.contains(slot))
            || self
                .by_folder_direct
                .get(&fid)
                .is_some_and(|bm| bm.contains(slot))
    }

    /// Returns just the first `limit` matching item IDs in display order — used for instant
    /// first-page hydration without even constructing the full snapshot when desired.
    pub fn query_first_page_ids(
        &self,
        query: &LiveQuery,
        fts_item_ids: Option<&[u32]>,
        limit: usize,
    ) -> Vec<u32> {
        if limit == 0 {
            return Vec::new();
        }
        let matched = self.evaluate_filter(query, fts_item_ids);
        if matched.is_empty() {
            return Vec::new();
        }
        let (sort_key, sort_dir) = effective_sort(query);
        let slots = match query
            .extra
            .similar
            .as_ref()
            .or(query.extra.semantic.as_ref())
        {
            Some(similar) => self.similar_slots(&matched, &similar.ids, Some(limit)),
            None => self.order_slots(&matched, sort_key, sort_dir, Some(limit)),
        };
        slots.into_iter().map(|s| self.ids[s as usize]).collect()
    }

    fn order_slots(
        &self,
        matched: &RoaringBitmap,
        sort_key: SortKey,
        sort_dir: SortDir,
        limit: Option<usize>,
    ) -> Vec<u32> {
        let count = matched.len() as usize;
        let out_cap = limit.map_or(count, |l| l.min(count));
        if out_cap == 0 {
            return Vec::new();
        }

        // Random order: sort matched slots by deterministic hash (partial select when limited).
        if let SortKey::Random(seed) = sort_key {
            let mut slots: Vec<u32> = matched.iter().collect();
            let cmp = |&a: &u32, &b: &u32| {
                let id_a = self.ids[a as usize];
                let id_b = self.ids[b as usize];
                let ord = random_rank(id_a, seed)
                    .cmp(&random_rank(id_b, seed))
                    .then_with(|| id_a.cmp(&id_b));
                if sort_dir == SortDir::Asc {
                    ord
                } else {
                    ord.reverse()
                }
            };
            if let Some(l) = limit
                && l < slots.len()
            {
                slots.select_nth_unstable_by(l, cmp);
                slots.truncate(l);
            }
            if slots.len() >= 16_384 {
                slots.par_sort_unstable_by(cmp);
            } else {
                slots.sort_unstable_by(cmp);
            }
            return slots;
        }

        // Fast adaptive path: for selective subsets (< 10% of catalog), sorting (or selecting
        // top-K from) matched slots directly is O(K) / O(K log K) instead of scanning the full
        // 1.5M-item permutation! Works for BOTH full snapshots AND first-page `LIMIT` queries.
        let selective = count * 10 < self.ids.len();
        if selective {
            let mut slots: Vec<u32> = matched.iter().collect();
            if let Some(l) = limit
                && l < slots.len()
            {
                slots.select_nth_unstable_by(l, |&a, &b| {
                    self.compare_slots(a, b, sort_key, sort_dir)
                });
                slots.truncate(l);
            }
            if slots.len() >= 16_384 {
                slots.par_sort_unstable_by(|&a, &b| self.compare_slots(a, b, sort_key, sort_dir));
            } else {
                slots.sort_unstable_by(|&a, &b| self.compare_slots(a, b, sort_key, sort_dir));
            }
            return slots;
        }

        // Permutation scan path (optimal for large sets and for `LIMIT` first-page queries!).
        let (perm, forward) = match sort_key {
            SortKey::CreatedAt | SortKey::ManualFolderOrder => {
                (&self.by_created_desc, sort_dir == SortDir::Desc)
            }
            SortKey::ModifiedAt => (&self.by_modified_desc, sort_dir == SortDir::Desc),
            SortKey::SizeBytes => (&self.by_size_desc, sort_dir == SortDir::Desc),
            SortKey::Rating => (&self.by_rating_desc, sort_dir == SortDir::Desc),
            SortKey::Name => (&self.by_name_asc, sort_dir == SortDir::Asc),
            SortKey::Random(_) => unreachable!(),
        };

        let mut out = Vec::with_capacity(out_cap);
        if forward {
            for &slot in perm {
                if matched.contains(slot) {
                    out.push(slot);
                    if out.len() >= out_cap {
                        break;
                    }
                }
            }
        } else {
            for &slot in perm.iter().rev() {
                if matched.contains(slot) {
                    out.push(slot);
                    if out.len() >= out_cap {
                        break;
                    }
                }
            }
        }
        out
    }

    #[inline]
    fn compare_slots(&self, a: u32, b: u32, key: SortKey, dir: SortDir) -> Ordering {
        let (ai, bi) = (a as usize, b as usize);
        let base = match key {
            SortKey::CreatedAt | SortKey::ManualFolderOrder => self.created_at_ms[bi]
                .cmp(&self.created_at_ms[ai])
                .then_with(|| self.ids[bi].cmp(&self.ids[ai])),
            SortKey::ModifiedAt => self.modified_at_ms[bi]
                .cmp(&self.modified_at_ms[ai])
                .then_with(|| self.ids[bi].cmp(&self.ids[ai])),
            SortKey::SizeBytes => self.size_bytes[bi]
                .cmp(&self.size_bytes[ai])
                .then_with(|| self.ids[bi].cmp(&self.ids[ai])),
            SortKey::Rating => self.rating[bi]
                .cmp(&self.rating[ai])
                .then_with(|| self.created_at_ms[bi].cmp(&self.created_at_ms[ai]))
                .then_with(|| self.ids[bi].cmp(&self.ids[ai])),
            SortKey::Name => self.name_lower[ai]
                .cmp(&self.name_lower[bi])
                .then_with(|| self.ids[ai].cmp(&self.ids[bi])),
            SortKey::Random(seed) => random_rank(self.ids[ai], seed)
                .cmp(&random_rank(self.ids[bi], seed))
                .then_with(|| self.ids[ai].cmp(&self.ids[bi])),
        };
        let default_is_desc = !matches!(key, SortKey::Name | SortKey::Random(_));
        if (dir == SortDir::Desc) == default_is_desc {
            base
        } else {
            base.reverse()
        }
    }

    /// Instant O(1) library counts directly from RoaringBitmap cardinalities.
    #[cfg(test)]
    pub fn counts(&self) -> LibraryCounts {
        self.counts_excluding(&[])
    }

    /// Library counts excluding items belonging to any folder in `excluded_folders`.
    pub fn counts_excluding(&self, excluded_folders: &[FolderId]) -> LibraryCounts {
        let active = self.visible_active(excluded_folders);
        let trashed = self.visible_trashed(excluded_folders);
        LibraryCounts {
            total_items: active.len() as u32,
            unsorted: active.intersection_len(&self.unsorted) as u32,
            untagged: active.intersection_len(&self.untagged) as u32,
            favourites: active.intersection_len(&self.favorites) as u32,
            trash: trashed.len() as u32,
        }
    }

    /// Distinct normalized extensions present among active non-locked items, sorted by descending
    /// frequency.
    pub fn list_extensions_excluding(&self, excluded_folders: &[FolderId]) -> Vec<(String, u32)> {
        let visible = self.visible_active(excluded_folders);
        let mut out: Vec<(String, u32)> = self
            .by_ext
            .iter()
            .filter_map(|(ext, bm)| {
                let c = bm.intersection_len(&visible) as u32;
                (c > 0).then(|| (ext.clone(), c))
            })
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    /// Returns `(similar_item_ids, more_count)` for items sharing the given dominant RGB color
    /// bucket (excluding `exclude_id` and any item in `excluded_folders`), in < 0.2ms.
    pub fn similar_by_rgb(
        &self,
        r: u8,
        g: u8,
        b: u8,
        exclude_id: ItemId,
        limit: usize,
        excluded_folders: &[FolderId],
    ) -> (Vec<ItemId>, u32) {
        let bucket = classify_rgb_color(r, g, b);
        let visible = self.visible_active(excluded_folders);
        let bm = &self.by_color[color_bucket_index(bucket)] & visible.as_ref();
        let exclude_slot = self.slot_of(exclude_id.0);
        let total_matches = bm
            .len()
            .saturating_sub(u64::from(exclude_slot.is_some_and(|s| bm.contains(s))))
            as u32;
        let mut out = Vec::with_capacity(limit);
        for slot in bm.iter() {
            if Some(slot) == exclude_slot {
                continue;
            }
            out.push(ItemId(self.ids[slot as usize]));
            if out.len() >= limit {
                break;
            }
        }
        let more = total_matches.saturating_sub(out.len() as u32);
        (out, more)
    }

    // --- Incremental mutation helpers (keep RAM catalog in lockstep with SQLite edits!) ---

    /// Pins (or with `None` unpins) the explicit cover item of `fid`.
    pub fn set_folder_cover_item(&mut self, fid: FolderId, item: Option<ItemId>) {
        match item {
            Some(id) => {
                self.folder_cover_item.insert(fid, id.0);
            }
            None => {
                self.folder_cover_item.remove(&fid);
            }
        }
    }

    /// Keeps the folder-description search text in step with an edited description
    /// (`None` / blank = no description).
    pub fn set_folder_description(&mut self, fid: FolderId, description: Option<&str>) {
        self.folder_descs.retain(|(id, _)| *id != fid);
        if let Some(text) = description.map(str::trim).filter(|t| !t.is_empty()) {
            self.folder_descs.push((fid, text.to_lowercase()));
        }
    }

    pub fn set_favorite(&mut self, ids: &[ItemId], fav: bool) {
        if !ids.is_empty() {
            self.invalidate_views(&[SmartViewKind::Favorites]);
        }
        for id in ids {
            if let Some(slot) = self.slot_of(id.0) {
                if fav {
                    self.favorites.insert(slot);
                } else {
                    self.favorites.remove(slot);
                }
            }
        }
    }

    pub fn set_seen(&mut self, ids: &[ItemId], seen: bool) {
        if !ids.is_empty() {
            // No smart view filters on `unseen`; only `is:unseen`-style recent queries change.
            self.invalidate_recent_queries();
        }
        for id in ids {
            if let Some(slot) = self.slot_of(id.0) {
                if seen {
                    self.unseen.remove(slot);
                } else {
                    self.unseen.insert(slot);
                }
            }
        }
    }

    /// Mirrors a SQL `modified_at_ms = stamp` bump: stamps the items, re-sorts the
    /// date-modified permutation and drops the snapshots that depended on it. Every catalog
    /// patch for an edit that bumps `modified_at_ms` calls this, so the Date Modified filter and
    /// sort read what SQL would.
    pub fn touch_modified(&mut self, ids: &[ItemId], stamp: i64) {
        let mut slots = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(slot) = self.slot_of(id.0) {
                self.modified_at_ms[slot as usize] = stamp;
                slots.push(slot);
            }
        }
        if !slots.is_empty() {
            self.reposition_modified(slots);
        }
    }

    /// Replaces the colour-bucket and OKLab-bin bitmaps for `id`, stamps `modified_at_ms`, and
    /// drops cached snapshots affected by the updated palette or modified timestamp.
    pub fn set_palettes(&mut self, id: ItemId, palettes: &[phoenix_core::ColorSwatch], stamp: i64) {
        let Some(slot) = self.slot_of(id.0) else {
            return;
        };
        for bm in &mut self.by_color {
            bm.remove(slot);
        }
        for bm in self.by_oklab_bin.values_mut() {
            bm.remove(slot);
        }
        for (rank, sw) in palettes.iter().enumerate() {
            let ratio = if sw.ratio > 1.0 {
                f64::from(sw.ratio) / 100.0
            } else {
                f64::from(sw.ratio)
            };
            if rank == 0 || ratio >= 0.10 {
                let placeholder = sw.r == 0 && sw.g == 0 && sw.b == 0 && sw.oklab_bin != 0;
                if placeholder {
                    for bucket in ColorFilterBucket::ALL {
                        if crate::library::bins_for_color(bucket).contains(&sw.oklab_bin) {
                            self.by_color[color_bucket_index(bucket)].insert(slot);
                        }
                    }
                } else {
                    let bucket = classify_rgb_color(sw.r, sw.g, sw.b);
                    self.by_color[color_bucket_index(bucket)].insert(slot);
                }
                self.by_oklab_bin
                    .entry(sw.oklab_bin)
                    .or_default()
                    .insert(slot);
                let exact_bin = phoenix_media::palette::srgb_to_oklab_bin(sw.r, sw.g, sw.b);
                if !placeholder && exact_bin != sw.oklab_bin {
                    self.by_oklab_bin.entry(exact_bin).or_default().insert(slot);
                }
            }
        }
        self.touch_modified(&[id], stamp);
    }

    /// Puts the slots whose `modified_at_ms` just changed back in order in `by_modified_desc`.
    /// Uses an incremental O(N + K log K) merge for small/medium batches (including older Undo
    /// stamps) and only falls back to a full parallel sort on massive bulk edits (`K * 16 >= N`).
    fn reposition_modified(&mut self, mut touched: Vec<u32>) {
        if touched.is_empty() {
            return;
        }
        let modified = &self.modified_at_ms;
        let item_ids = &self.ids;
        reposition_permutation(&mut self.by_modified_desc, &mut touched, |a, b| {
            modified[b as usize]
                .cmp(&modified[a as usize])
                .then_with(|| item_ids[b as usize].cmp(&item_ids[a as usize]))
        });
        self.invalidate_sort_keys(&[SortKey::ModifiedAt]);
    }

    pub fn set_ratings_batch(&mut self, pairs: &[(ItemId, u8)], stamp: i64) {
        let mut touched_modified = Vec::with_capacity(pairs.len());
        let mut touched_rating = Vec::new();
        for &(id, new_rating) in pairs {
            let clamped = clamp_rating(new_rating);
            if let Some(slot) = self.slot_of(id.0) {
                let s = slot as usize;
                self.modified_at_ms[s] = stamp;
                touched_modified.push(slot);
                let old = self.rating[s];
                if old != clamped {
                    self.by_rating[usize::from(old)].remove(slot);
                    self.by_rating[usize::from(clamped)].insert(slot);
                    self.rating[s] = clamped;
                    touched_rating.push(slot);
                }
            }
        }
        if !touched_modified.is_empty() {
            self.reposition_modified(touched_modified);
        }
        if !touched_rating.is_empty() {
            let rating = &self.rating;
            let created = &self.created_at_ms;
            let item_ids = &self.ids;
            reposition_permutation(&mut self.by_rating_desc, &mut touched_rating, |a, b| {
                rating[b as usize]
                    .cmp(&rating[a as usize])
                    .then_with(|| created[b as usize].cmp(&created[a as usize]))
                    .then_with(|| item_ids[b as usize].cmp(&item_ids[a as usize]))
            });
            self.invalidate_sort_keys(&[SortKey::Rating]);
        }
    }

    pub fn set_trashed(&mut self, ids: &[ItemId], trashed: bool) {
        if !ids.is_empty() {
            self.clear_snapshot_cache();
        }
        for id in ids {
            if let Some(slot) = self.slot_of(id.0) {
                if trashed {
                    self.active.remove(slot);
                    self.trashed.insert(slot);
                } else {
                    self.trashed.remove(slot);
                    self.active.insert(slot);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn remove_items(&mut self, ids: &[ItemId]) {
        if !ids.is_empty() {
            self.clear_snapshot_cache();
        }
        for id in ids {
            if let Some(slot) = self.slot_of(id.0) {
                self.active.remove(slot);
                self.trashed.remove(slot);
                self.favorites.remove(slot);
                self.unseen.remove(slot);
                self.untagged.remove(slot);
                self.unsorted.remove(slot);
            }
        }
    }

    /// Applies a batch of text edits made by an Action (names, notes, URLs) in one pass:
    /// incrementally repositions affected permutations once for the whole batch.
    pub fn apply_text_batch(
        &mut self,
        kind: TextField,
        pairs: &[(ItemId, Option<String>)],
        stamp: i64,
    ) {
        self.apply_text_batch_stamped(kind, pairs, |_| stamp);
    }

    /// Keep the one-pass permutation update even when each transaction has its own time.
    pub(crate) fn apply_text_batch_stamped(
        &mut self,
        kind: TextField,
        pairs: &[(ItemId, Option<String>)],
        stamp_at: impl Fn(usize) -> i64,
    ) {
        if pairs.is_empty() {
            return;
        }
        let mut touched_modified = Vec::with_capacity(pairs.len());
        let mut touched_name = if kind == TextField::Name {
            Vec::with_capacity(pairs.len())
        } else {
            Vec::new()
        };
        for (index, (id, value)) in pairs.iter().enumerate() {
            let Some(slot) = self.slot_of(id.0) else {
                continue;
            };
            let s = slot as usize;
            self.modified_at_ms[s] = stamp_at(index);
            touched_modified.push(slot);
            let present = value.as_deref().is_some_and(|v| !v.is_empty());
            match kind {
                TextField::Name => {
                    if let Some(name) = value {
                        let lower = name.to_lowercase();
                        if self.name_lower[s] != lower {
                            self.name_lower[s] = lower;
                            touched_name.push(slot);
                        }
                    }
                }
                TextField::Url => {
                    if present {
                        self.has_url.insert(slot);
                    } else {
                        self.has_url.remove(slot);
                    }
                }
                TextField::Note => {
                    if present {
                        self.has_note.insert(slot);
                    } else {
                        self.has_note.remove(slot);
                    }
                }
            }
        }
        if !touched_modified.is_empty() {
            self.reposition_modified(touched_modified);
        }
        if !touched_name.is_empty() {
            let names = &self.name_lower;
            let item_ids = &self.ids;
            reposition_permutation(&mut self.by_name_asc, &mut touched_name, |a, b| {
                names[a as usize]
                    .cmp(&names[b as usize])
                    .then_with(|| item_ids[a as usize].cmp(&item_ids[b as usize]))
            });
            self.invalidate_sort_keys(&[SortKey::Name]);
        }
    }

    pub(crate) fn merge_tag(&mut self, from: TagId, into: TagId) {
        self.invalidate_views(&[SmartViewKind::Untagged]);
        self.tag_names.retain(|(id, _)| *id != from);
        let former_parent = self.promote_children_of(from);
        // SQL keeps a confirmed assignment over a suggestion in either direction.
        if let Some(confirmed) = self.by_tag.remove(&from) {
            *self.by_tag.entry(into).or_default() |= confirmed;
        }
        if let Some(suggested) = self.by_suggested_tag.remove(&from) {
            // SQL refreshes tags_text only for the source tag's holders.
            self.untagged -= &suggested;
            *self.by_suggested_tag.entry(into).or_default() |= suggested;
        }
        if let Some(confirmed) = self.by_tag.get(&into)
            && let Some(suggested) = self.by_suggested_tag.get_mut(&into)
        {
            *suggested -= confirmed;
            if suggested.is_empty() {
                self.by_suggested_tag.remove(&into);
            }
        }
        self.by_tag_recursive.remove(&from);
        self.refresh_tag_ancestors(into);
        if let Some(parent) = former_parent {
            self.refresh_tag_ancestors(parent);
        }
    }

    pub(crate) fn delete_tag(&mut self, tag: TagId, holders: &[ItemId]) {
        self.remove_tag(holders, tag);
        let former_parent = self.promote_children_of(tag);
        self.by_tag.remove(&tag);
        self.by_tag_recursive.remove(&tag);
        self.by_suggested_tag.remove(&tag);
        self.tag_names.retain(|(id, _)| *id != tag);
        if let Some(parent) = former_parent {
            self.refresh_tag_ancestors(parent);
        }
        self.invalidate_recent_queries();
    }

    pub(crate) fn create_tag(&mut self, tag_id: TagId, name: &str, parent: Option<TagId>) {
        self.upsert_tag_name(tag_id, name);
        if let Some(parent) = parent {
            self.tag_parents.insert(tag_id, parent);
            let kids = self.tag_children.entry(parent).or_default();
            if !kids.contains(&tag_id) {
                kids.push(tag_id);
            }
        }
    }

    pub(crate) fn reparent_tag(&mut self, id: TagId, new_parent: Option<TagId>) {
        self.invalidate_recent_queries();
        if let Some(old) = self.tag_parents.remove(&id) {
            if let Some(children) = self.tag_children.get_mut(&old) {
                children.retain(|child| *child != id);
                if children.is_empty() {
                    self.tag_children.remove(&old);
                }
            }
            self.refresh_tag_ancestors(old);
        }
        if let Some(parent) = new_parent {
            self.tag_parents.insert(id, parent);
            let kids = self.tag_children.entry(parent).or_default();
            if !kids.contains(&id) {
                kids.push(id);
            }
            self.refresh_tag_ancestors(parent);
        }
    }

    /// Promotes direct children of `removed` to `removed`'s former parent and detaches `removed`
    /// from `tag_parents` / `tag_children`. Returns `removed`'s former parent.
    fn promote_children_of(&mut self, removed: TagId) -> Option<TagId> {
        let former_parent = self.tag_parents.remove(&removed);
        let children = self.tag_children.remove(&removed).unwrap_or_default();
        if let Some(parent) = former_parent {
            if let Some(siblings) = self.tag_children.get_mut(&parent) {
                siblings.retain(|&c| c != removed);
                for &child in &children {
                    if !siblings.contains(&child) {
                        siblings.push(child);
                    }
                }
                if siblings.is_empty() {
                    self.tag_children.remove(&parent);
                }
            } else if !children.is_empty() {
                self.tag_children.insert(parent, children.clone());
            }
        }
        for child in children {
            match former_parent {
                Some(parent) => {
                    self.tag_parents.insert(child, parent);
                }
                None => {
                    self.tag_parents.remove(&child);
                }
            }
        }
        former_parent
    }

    fn tag_ancestor_chain(&self, tag_id: TagId) -> Vec<TagId> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = Some(tag_id);
        while let Some(t) = cur {
            if !seen.insert(t) {
                break;
            }
            chain.push(t);
            cur = self.tag_parents.get(&t).copied();
        }
        chain
    }

    fn refresh_tag_ancestors(&mut self, start: TagId) {
        for id in self.tag_ancestor_chain(start) {
            let mut members = self.by_tag.get(&id).cloned().unwrap_or_default();
            if let Some(children) = self.tag_children.get(&id) {
                for child in children {
                    if let Some(subtree) = self.by_tag_recursive.get(child) {
                        members |= subtree;
                    }
                }
            }
            if members.is_empty() {
                self.by_tag_recursive.remove(&id);
            } else {
                self.by_tag_recursive.insert(id, members);
            }
        }
    }

    /// Active, non-locked recursive item count per tag (including descendant tags), respecting
    /// locked `excluded_folders`.
    pub fn recursive_tag_counts(&self, excluded_folders: &[FolderId]) -> HashMap<TagId, u32> {
        let mut visible = self.active.clone();
        for fid in excluded_folders {
            if let Some(bm) = self.by_folder_recursive.get(fid) {
                visible -= bm;
            }
        }
        let mut out = HashMap::with_capacity(self.by_tag_recursive.len());
        for (&tid, bm) in &self.by_tag_recursive {
            let count = bm.intersection_len(&visible) as u32;
            if count > 0 {
                out.insert(tid, count);
            }
        }
        out
    }

    pub fn upsert_tag_name(&mut self, tag_id: TagId, name: &str) {
        let lower = name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return;
        }
        // Short in-RAM searches match tag names.
        self.invalidate_recent_queries();
        if let Some(entry) = self.tag_names.iter_mut().find(|(id, _)| *id == tag_id) {
            entry.1 = lower;
        } else {
            self.tag_names.push((tag_id, lower));
        }
    }

    pub fn add_tag(&mut self, ids: &[ItemId], tag_id: TagId) {
        if !ids.is_empty() {
            self.invalidate_views(&[SmartViewKind::Untagged]);
        }
        let slots: Vec<u32> = ids.iter().filter_map(|id| self.slot_of(id.0)).collect();
        let ancestors = self.tag_ancestor_chain(tag_id);
        let bm = self.by_tag.entry(tag_id).or_default();
        for &slot in &slots {
            bm.insert(slot);
            self.untagged.remove(slot);
            if let Some(s_bm) = self.by_suggested_tag.get_mut(&tag_id) {
                s_bm.remove(slot);
            }
        }
        if !slots.is_empty() {
            for anc in ancestors {
                let rec = self.by_tag_recursive.entry(anc).or_default();
                for &slot in &slots {
                    rec.insert(slot);
                }
            }
        }
    }

    /// Suggestions participate in tags_text and have their own bitmap. A
    /// suggestion must never inflate the count of confirmed tags.
    pub fn add_suggestion(&mut self, item: ItemId, tag_id: TagId) {
        if let Some(slot) = self.slot_of(item.0) {
            self.invalidate_views(&[SmartViewKind::Untagged]);
            self.by_suggested_tag
                .entry(tag_id)
                .or_default()
                .insert(slot);
            self.untagged.remove(slot);
        }
    }

    /// Confirmed tags on `ids` with how many of them carry each, most common first (see
    /// [`sort_tag_counts`]): one bitmap intersection per tag. Unknown ids are skipped.
    pub fn confirmed_tag_counts(&self, ids: &[ItemId]) -> Vec<(TagId, u32)> {
        let slots: RoaringBitmap = ids.iter().filter_map(|id| self.slot_of(id.0)).collect();
        if slots.is_empty() {
            return Vec::new();
        }
        let mut counts: Vec<(TagId, u32)> = self
            .by_tag
            .iter()
            .filter_map(|(&tag, bm)| {
                let count = bm.intersection_len(&slots);
                (count > 0).then_some((tag, count as u32))
            })
            .collect();
        sort_tag_counts(&mut counts);
        counts
    }

    pub fn remove_tag(&mut self, ids: &[ItemId], tag_id: TagId) {
        self.remove_assignments(ids.iter().map(|&item| (item, tag_id)));
    }

    pub fn remove_assignments(&mut self, assignments: impl IntoIterator<Item = (ItemId, TagId)>) {
        let mut slots = RoaringBitmap::new();
        let mut touched_tags = HashSet::new();
        for (item, tag) in assignments {
            let Some(slot) = self.slot_of(item.0) else {
                continue;
            };
            slots.insert(slot);
            if let Some(bm) = self.by_tag.get_mut(&tag)
                && bm.remove(slot)
            {
                touched_tags.insert(tag);
            }
            if let Some(bm) = self.by_suggested_tag.get_mut(&tag) {
                bm.remove(slot);
            }
        }
        for tag in touched_tags {
            self.refresh_tag_ancestors(tag);
        }
        if slots.is_empty() {
            return;
        }
        self.invalidate_views(&[SmartViewKind::Untagged]);
        // All affected items at once: subtract every tag bitmap from the candidates, stopping
        // as soon as none are left. Whatever survives has no confirmed or suggested tag.
        let mut now_untagged = slots;
        for bm in self.by_tag.values().chain(self.by_suggested_tag.values()) {
            now_untagged -= bm;
            if now_untagged.is_empty() {
                return;
            }
        }
        self.untagged |= &now_untagged;
    }

    pub(crate) fn add_folder(&mut self, id: FolderId, parent: Option<FolderId>, name: &str) {
        self.invalidate_recent_queries();
        self.folder_names.push((id, name.to_lowercase()));
        if let Some(parent) = parent {
            self.folder_parents.insert(id, parent);
            // New folders are always appended after existing siblings.
            self.folder_children.entry(parent).or_default().push(id);
        }
    }

    pub(crate) fn rename_folder(&mut self, id: FolderId, name: &str, siblings: Vec<FolderId>) {
        self.invalidate_recent_queries();
        if let Some(entry) = self.folder_names.iter_mut().find(|(fid, _)| *fid == id) {
            entry.1 = name.to_lowercase();
        }
        if let Some(&parent) = self.folder_parents.get(&id) {
            self.folder_children.insert(parent, siblings);
        }
    }

    // Changing the tree only affects the old and new ancestor chains. Re-union
    // each level from its children so shared items survive a move or a deletion.
    fn refresh_ancestors(&mut self, parent: FolderId) {
        for id in self.ancestor_chain(parent) {
            let mut members = self.by_folder_direct.get(&id).cloned().unwrap_or_default();
            if let Some(children) = self.folder_children.get(&id) {
                for child in children {
                    if let Some(subtree) = self.by_folder_recursive.get(child) {
                        members |= subtree;
                    }
                }
            }
            if members.is_empty() {
                self.by_folder_recursive.remove(&id);
            } else {
                self.by_folder_recursive.insert(id, members);
            }
        }
    }

    pub(crate) fn move_folder(
        &mut self,
        id: FolderId,
        parent: Option<FolderId>,
        siblings: Vec<FolderId>,
    ) {
        self.invalidate_recent_queries();
        if let Some(old) = self.folder_parents.remove(&id) {
            if let Some(children) = self.folder_children.get_mut(&old) {
                children.retain(|child| *child != id);
                if children.is_empty() {
                    self.folder_children.remove(&old);
                }
            }
            self.refresh_ancestors(old);
        }
        if let Some(parent) = parent {
            self.folder_parents.insert(id, parent);
            self.folder_children.insert(parent, siblings);
            self.refresh_ancestors(parent);
        }
    }

    pub(crate) fn delete_folders(
        &mut self,
        removed: &[FolderId],
        reparented: &[(FolderId, Option<FolderId>, i32)],
        stamp: i64,
    ) {
        self.invalidate_views(&[SmartViewKind::Unsorted]);
        let parent = removed
            .first()
            .and_then(|id| self.folder_parents.get(id))
            .copied();
        let deleted: HashSet<_> = removed.iter().copied().collect();
        self.folder_names.retain(|(id, _)| !deleted.contains(id));
        self.folder_descs.retain(|(id, _)| !deleted.contains(id));
        let mut detached = RoaringBitmap::new();
        for id in removed {
            self.folder_cover_item.remove(id);
            self.folder_parents.remove(id);
            self.folder_children.remove(id);
            self.by_folder_recursive.remove(id);
            if let Some(items) = self.by_folder_direct.remove(id) {
                detached |= items;
            }
        }
        for &(child, dest, _) in reparented {
            if let Some(dest) = dest {
                self.folder_parents.insert(child, dest);
            } else {
                self.folder_parents.remove(&child);
            }
        }
        if let Some(parent) = parent {
            let siblings = self.folder_children.entry(parent).or_default();
            siblings.retain(|id| !deleted.contains(id));
            // SQL appends surviving children in this same order.
            siblings.extend(reparented.iter().map(|&(id, _, _)| id));
            if siblings.is_empty() {
                self.folder_children.remove(&parent);
            }
            self.refresh_ancestors(parent);
        }
        let ids = detached
            .iter()
            .map(|slot| ItemId(self.ids[slot as usize]))
            .collect::<Vec<_>>();
        self.touch_modified(&ids, stamp);
        for members in self.by_folder_direct.values() {
            if detached.is_empty() {
                break;
            }
            detached -= members;
        }
        self.unsorted |= detached;
    }

    pub fn add_to_folder(&mut self, ids: &[ItemId], folder_id: FolderId) {
        if !ids.is_empty() {
            self.invalidate_views(&[SmartViewKind::Unsorted]);
        }
        let ancestors = self.ancestor_chain(folder_id);
        for id in ids {
            if let Some(slot) = self.slot_of(id.0) {
                self.by_folder_direct
                    .entry(folder_id)
                    .or_default()
                    .insert(slot);
                for &anc in &ancestors {
                    self.by_folder_recursive
                        .entry(anc)
                        .or_default()
                        .insert(slot);
                }
                self.unsorted.remove(slot);
            }
        }
    }

    /// Takes `ids` out of `folder_id` (the in-memory twin of removing their membership): the
    /// folder's direct set, the recursive sets of it and of every ancestor (an item stays in an
    /// ancestor while it is directly in another folder of that subtree) and the Unsorted set.
    pub fn remove_from_folder(&mut self, ids: &[ItemId], folder_id: FolderId) {
        let slots: RoaringBitmap = ids.iter().filter_map(|id| self.slot_of(id.0)).collect();
        if slots.is_empty() {
            return;
        }
        self.invalidate_views(&[SmartViewKind::Unsorted]);
        if let Some(direct) = self.by_folder_direct.get_mut(&folder_id) {
            *direct -= &slots;
        }
        for anc in self.ancestor_chain(folder_id) {
            // What the subtree of `anc` still holds directly.
            let mut keep = RoaringBitmap::new();
            let mut stack = vec![anc];
            let mut seen = HashSet::new();
            while let Some(cur) = stack.pop() {
                if !seen.insert(cur) {
                    continue;
                }
                if let Some(direct) = self.by_folder_direct.get(&cur) {
                    keep |= &(direct & &slots);
                }
                if let Some(children) = self.folder_children.get(&cur) {
                    stack.extend(children.iter().copied());
                }
            }
            if let Some(recursive) = self.by_folder_recursive.get_mut(&anc) {
                *recursive -= &(&slots - &keep);
            }
        }
        // Items now in no folder at all are Unsorted again.
        let mut found = RoaringBitmap::new();
        for (fid, recursive) in &self.by_folder_recursive {
            if self.folder_parents.contains_key(fid) {
                continue;
            }
            found |= &(recursive & &slots);
            if found.len() == slots.len() {
                break;
            }
        }
        self.unsorted |= &(&slots - &found);
    }

    fn ancestor_chain(&self, folder_id: FolderId) -> Vec<FolderId> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = Some(folder_id);
        while let Some(f) = cur {
            if !seen.insert(f) {
                break;
            }
            chain.push(f);
            cur = self.folder_parents.get(&f).copied();
        }
        chain
    }
}

/// Repositions `touched` slots inside an already-sorted `perm` without reallocating `perm`.
///
/// For small batches (`K * 16 < N`), sorts only the `K` touched slots (`O(K log K)`), strips
/// them out in one linear `retain` pass, resizes `perm` back to `N` (reusing existing capacity),
/// and merges backwards from `N - 1` down to `0`, stopping as soon as all `K` slots are placed.
/// Massive bulk edits fall back to a parallel full sort.
fn reposition_permutation<F>(perm: &mut Vec<u32>, touched: &mut Vec<u32>, cmp: F)
where
    F: Fn(u32, u32) -> Ordering + Sync,
{
    if touched.is_empty() || perm.len() <= 1 {
        return;
    }
    touched.sort_unstable();
    touched.dedup();
    if touched.len().saturating_mul(16) >= perm.len() {
        perm.par_sort_unstable_by(|&a, &b| cmp(a, b));
        return;
    }

    let orig_len = perm.len();
    match touched.as_slice() {
        [only] => {
            let only = *only;
            perm.retain(|&slot| slot != only);
        }
        slice if slice.len() <= 8 => {
            perm.retain(|slot| !slice.contains(slot));
        }
        slice => {
            let set = RoaringBitmap::from_sorted_iter(slice.iter().copied())
                .expect("touched is sorted and deduplicated");
            perm.retain(|&slot| !set.contains(slot));
        }
    }
    let kept = perm.len();
    assert_eq!(
        kept + touched.len(),
        orig_len,
        "touched slots must belong to permutation"
    );

    if touched.len() > 1 {
        if touched.len() >= 16_384 {
            touched.par_sort_unstable_by(|&a, &b| cmp(a, b));
        } else {
            touched.sort_unstable_by(|&a, &b| cmp(a, b));
        }
    }

    // `retain` never shrinks capacity, so resizing back to `orig_len` does not reallocate.
    perm.resize(orig_len, 0);
    let mut i = kept;
    let mut j = touched.len();
    let mut write = orig_len;
    while j > 0 {
        write -= 1;
        if i > 0 && cmp(perm[i - 1], touched[j - 1]) == Ordering::Greater {
            i -= 1;
            perm[write] = perm[i];
        } else {
            j -= 1;
            perm[write] = touched[j];
        }
    }
}

/// Most common tag first, ties by tag id.
pub(crate) fn sort_tag_counts(counts: &mut [(TagId, u32)]) {
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.0.cmp(&b.0.0)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_color_classifier_maps_all_nine_buckets_accurately() {
        assert_eq!(classify_rgb_color(230, 30, 30), ColorFilterBucket::Red);
        assert_eq!(classify_rgb_color(245, 130, 20), ColorFilterBucket::Orange);
        assert_eq!(classify_rgb_color(245, 225, 20), ColorFilterBucket::Yellow);
        assert_eq!(classify_rgb_color(40, 200, 70), ColorFilterBucket::Green);
        assert_eq!(classify_rgb_color(20, 210, 210), ColorFilterBucket::Cyan);
        assert_eq!(classify_rgb_color(35, 110, 245), ColorFilterBucket::Blue);
        assert_eq!(classify_rgb_color(145, 60, 240), ColorFilterBucket::Purple);
        assert_eq!(classify_rgb_color(240, 70, 175), ColorFilterBucket::Pink);
        assert_eq!(
            classify_rgb_color(128, 128, 128),
            ColorFilterBucket::Monochrome
        );
        assert_eq!(
            classify_rgb_color(15, 15, 15),
            ColorFilterBucket::Monochrome
        );
        assert_eq!(
            classify_rgb_color(248, 248, 248),
            ColorFilterBucket::Monochrome
        );
    }

    fn expected_modified_order(cat: &FastCatalog) -> Vec<u32> {
        let mut slots: Vec<u32> = (0..cat.ids.len() as u32).collect();
        slots.sort_by(|&a, &b| {
            (cat.modified_at_ms[b as usize], cat.ids[b as usize])
                .cmp(&(cat.modified_at_ms[a as usize], cat.ids[a as usize]))
        });
        slots
    }

    #[test]
    fn touching_items_keeps_the_modified_order_exact_without_a_full_sort() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("mem db");
        phoenix_db::schema::configure_connection(&conn).expect("cfg");
        phoenix_db::schema::run_migrations(&mut conn).expect("migrate");
        for id in 1..=40i64 {
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, ?3, 'jpg', 'image', ?1, ?4)",
                rusqlite::params![id, format!("E{id}"), format!("n{id}"), (id * 7) % 13],
            )
            .unwrap();
        }
        let mut cat = FastCatalog::build_from_conn(&conn).expect("build");
        assert_eq!(cat.by_modified_desc, expected_modified_order(&cat));
        let ids = |list: &[u32]| list.iter().map(|n| ItemId(*n)).collect::<Vec<_>>();
        // Newer than everything: the touched slots lead, newest id first on a tie.
        cat.touch_modified(&ids(&[5, 30, 12]), 1_000);
        assert_eq!(cat.by_modified_desc, expected_modified_order(&cat));
        let lead: Vec<u32> = cat.by_modified_desc[..3]
            .iter()
            .map(|&s| cat.ids[s as usize])
            .collect();
        assert_eq!(lead, vec![30, 12, 5]);
        // Touching the items that already lead, and one more, with a newer stamp.
        cat.touch_modified(&ids(&[12, 7]), 2_000);
        assert_eq!(cat.by_modified_desc, expected_modified_order(&cat));
        // Not newer than the head (an Undo stamping an old time): merges incrementally.
        cat.touch_modified(&ids(&[7, 1, 999]), 3);
        assert_eq!(cat.by_modified_desc, expected_modified_order(&cat));
        // Ratings stamp the same way.
        cat.set_ratings_batch(&[(ItemId(20), 4), (ItemId(21), 2)], 5_000);
        assert_eq!(cat.by_modified_desc, expected_modified_order(&cat));
        cat.set_ratings_batch(&[(ItemId(2), 1)], 0);
        assert_eq!(cat.by_modified_desc, expected_modified_order(&cat));
    }

    #[test]
    fn fast_catalog_filters_folders_colors_and_sorts_in_memory() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("mem db");
        phoenix_db::schema::configure_connection(&conn).expect("cfg");
        phoenix_db::schema::run_migrations(&mut conn).expect("migrate");

        conn.execute(
            "INSERT INTO folders (id, name, modified_at_ms, sort_order, pinned) VALUES (1, 'Root', 1, 0, 0), (2, 'Child', 1, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute("UPDATE folders SET parent_id = 1 WHERE id = 2", [])
            .unwrap();
        conn.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms, rating, content_rating, favourite, seen, tags_text)
             VALUES
               (10, 'E10', 'alpha_red', 'jpeg', 'image', 1000, 800, 1200, 100, 100, 5, 'unrated', 1, 0, 'red'),
               (20, 'E20', 'beta_blue', 'mp4', 'video', 5000, 1920, 1080, 200, 300, 3, 'unrated', 0, 1, ''),
               (30, 'E30', 'gamma_sq', 'png', 'image', 2000, 1000, 1000, 300, 200, 4, 'unrated', 0, 0, '')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO item_folders (item_id, folder_id, position) VALUES (10, 2, 0)",
            [],
        )
        .unwrap();
        // Deliberately write wrong oklab_bin (0) as old Eagle parser did, with accurate RGB.
        conn.execute(
            "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
             VALUES (10, 0, 240, 30, 30, 60.0, 0), (20, 0, 30, 100, 240, 50.0, 0)",
            [],
        )
        .unwrap();

        let mut cat = FastCatalog::build_from_conn(&conn).expect("build catalog");
        let base_query = || LiveQuery {
            folder: None,
            search: String::new(),
            filter: phoenix_core::Filter::default(),
            include_subfolders: true,
            orientation: None,
            color: None,
            untagged_only: false,
            unsorted_only: false,
            trash_view: false,
            sort_key: SortKey::CreatedAt,
            sort_dir: SortDir::Desc,
            extra: Default::default(),
        };

        // Recursive folder jump on parent folder 1 finds item 10 in child folder 2.
        let mut q = base_query();
        q.folder = Some(FolderId(1));
        assert_eq!(cat.query_snapshot(&q, None).ids, vec![10]);

        // Color filter finds Red item 10 even with old wrong oklab_bin!
        let mut q = base_query();
        q.color = Some(ColorFilterBucket::Red);
        assert_eq!(cat.query_snapshot(&q, None).ids, vec![10]);

        // JPG extension alias matches `jpeg`!
        let mut q = base_query();
        q.filter.extensions = vec!["jpg".into()];
        assert_eq!(cat.query_snapshot(&q, None).ids, vec![10]);

        // Orientation filter: Square -> item 30.
        let mut q = base_query();
        q.orientation = Some(OrientationFilter::Square);
        assert_eq!(cat.query_snapshot(&q, None).ids, vec![30]);

        // Rating >= 4 + CreatedAt Desc -> [30, 10].
        let mut q = base_query();
        q.filter.min_rating = Some(4);
        assert_eq!(cat.query_snapshot(&q, None).ids, vec![30, 10]);

        // Incremental mutation: mark item 20 favorite -> immediately reflected!
        cat.set_favorite(&[ItemId(20)], true);
        let mut q = base_query();
        q.filter.favourite_only = true;
        assert_eq!(cat.query_snapshot(&q, None).ids, vec![20, 10]);

        // In-RAM cover candidates: parent folder 1 borrows child folder 2's active item 10.
        assert_eq!(cat.cover_candidate_ids(FolderId(2), 3), vec![10]);
        assert_eq!(cat.cover_candidate_ids(FolderId(1), 3), vec![10]);

        // Selective first-page limit returns exact top-K in display order.
        let mut q = base_query();
        q.folder = Some(FolderId(1));
        assert_eq!(cat.query_first_page_ids(&q, None, 1), vec![10]);

        // Search box DSL: operators are evaluated on bitmaps, never sent to text search.
        let search = |s: &str| {
            let mut q = base_query();
            q.search = s.to_string();
            cat.query_snapshot(&q, None).ids
        };
        assert_eq!(search("ext:MP4 rating:>=3"), vec![20]);
        assert_eq!(search("rating:<=4 is:unsorted"), vec![30, 20]);
        assert_eq!(search("folder:root is:fav"), vec![10]);
        assert_eq!(search("is:untagged ext:png"), vec![30]);
        assert_eq!(
            search("ext:jpg al"),
            vec![10],
            "residual short text still filters by name"
        );
        assert_eq!(search("kind:video gam"), Vec::<u32>::new());
    }

    /// Six active/trashed items covering every smart view (see `expected` below).
    fn smart_view_catalog() -> FastCatalog {
        let mut conn = rusqlite::Connection::open_in_memory().expect("mem db");
        phoenix_db::schema::configure_connection(&conn).expect("cfg");
        phoenix_db::schema::run_migrations(&mut conn).expect("migrate");
        conn.execute(
            "INSERT INTO folders (id, name, modified_at_ms, sort_order, pinned) VALUES (1, 'Root', 1, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms, rating, content_rating, favourite, seen, tags_text, trashed_at_ms)
             VALUES
               (10, 'E10', 'a', 'jpg', 'image', 1, 10, 10, 100, 100, 0, 'unrated', 1, 0, 'red', NULL),
               (20, 'E20', 'b', 'jpg', 'image', 1, 10, 10, 200, 300, 0, 'unrated', 0, 0, '', NULL),
               (30, 'E30', 'c', 'jpg', 'image', 1, 10, 10, 300, 200, 0, 'unrated', 0, 0, '', NULL),
               (40, 'E40', 'd', 'jpg', 'image', 1, 10, 10, 400, 400, 0, 'unrated', 0, 0, '', 5)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO item_folders (item_id, folder_id, position) VALUES (10, 1, 0), (30, 1, 1)",
            [],
        )
        .unwrap();
        FastCatalog::build_from_conn(&conn).expect("build catalog")
    }

    /// The query each sidebar row builds (`sidebar.rs::open_*`).
    fn sidebar_query(view: &str) -> LiveQuery {
        let mut q = FastCatalog::smart_view_query(DEFAULT_SMART_VIEW_KEYS[0]);
        match view {
            "all" => {}
            "recent" => q.sort_key = SortKey::ModifiedAt,
            "unsorted" => {
                q.unsorted_only = true;
                q.sort_key = SortKey::ManualFolderOrder;
            }
            "favorites" => q.filter.favourite_only = true,
            "untagged" => q.untagged_only = true,
            "trash" => q.trash_view = true,
            other => panic!("unknown view {other}"),
        }
        q
    }

    const VIEWS: [(&str, &[u32]); 6] = [
        ("all", &[30, 20, 10]),
        ("recent", &[20, 30, 10]),
        ("unsorted", &[20]),
        ("favorites", &[10]),
        ("untagged", &[30, 20]),
        ("trash", &[40]),
    ];

    fn sync_ids(cat: &FastCatalog, q: &LiveQuery) -> Vec<u32> {
        cat.try_query_snapshot_sync(q, usize::MAX)
            .expect("uncapped sync query")
            .ids
            .clone()
    }

    #[test]
    fn smart_view_key_recognises_every_sidebar_view_and_nothing_else() {
        let keys: Vec<SmartViewKey> = VIEWS
            .iter()
            .map(|(v, _)| FastCatalog::smart_view_key(&sidebar_query(v)).expect(v))
            .collect();
        assert_eq!(
            keys,
            DEFAULT_SMART_VIEW_KEYS.to_vec(),
            "sidebar shapes are the defaults"
        );
        for key in DEFAULT_SMART_VIEW_KEYS {
            assert_eq!(
                FastCatalog::smart_view_key(&FastCatalog::smart_view_query(key)),
                Some(key)
            );
        }
        // A different sort of a smart view is still that view.
        let mut q = sidebar_query("trash");
        q.sort_key = SortKey::Name;
        q.sort_dir = SortDir::Asc;
        assert_eq!(
            FastCatalog::smart_view_key(&q),
            Some((SmartViewKind::Trash, SortKey::Name, SortDir::Asc))
        );

        let not_smart: [fn(&mut LiveQuery); 9] = [
            |q| q.folder = Some(FolderId(1)),
            |q| q.search = "ab".into(),
            |q| q.sort_key = SortKey::Random(7),
            |q| q.filter.min_rating = Some(3),
            |q| q.filter.unseen_only = true,
            |q| q.filter.extensions = vec!["png".into()],
            |q| q.color = Some(ColorFilterBucket::Red),
            |q| q.orientation = Some(OrientationFilter::Square),
            |q| {
                q.untagged_only = true;
                q.unsorted_only = true;
            },
        ];
        for edit in not_smart {
            let mut q = sidebar_query("all");
            edit(&mut q);
            assert_eq!(FastCatalog::smart_view_key(&q), None, "{q:?}");
        }
        // Manual order only needs SQL on a direct folder view.
        let mut q = sidebar_query("unsorted");
        assert!(!needs_sql_manual_order(&q));
        q.folder = Some(FolderId(1));
        assert!(
            !needs_sql_manual_order(&q),
            "recursive folders sort by created_at"
        );
        q.include_subfolders = false;
        assert!(needs_sql_manual_order(&q));
    }

    #[test]
    fn prewarmed_smart_views_hit_the_sync_path_above_the_item_cap() {
        let cat = smart_view_catalog();
        let warmed = cat.prewarm_smart_views();
        assert_eq!(warmed.len(), 6, "all six defaults built");
        assert!(
            warmed.iter().all(|s| !s.has_lookup()),
            "lookups are left to the caller"
        );
        assert!(
            cat.prewarm_smart_views().is_empty(),
            "second prewarm is a no-op"
        );

        for (view, expected) in VIEWS {
            let q = sidebar_query(view);
            // A cap of 0 proves the answer comes from the cache, never from a fresh build.
            let a = cat.try_query_snapshot_sync(&q, 0).expect(view);
            let b = cat.try_query_snapshot_sync(&q, 0).expect(view);
            assert!(Arc::ptr_eq(&a, &b), "{view}: O(1) Arc::clone");
            assert!(
                Arc::ptr_eq(&a, &cat.query_snapshot_arc(&q, None)),
                "{view}: async path too"
            );
            assert_eq!(a.ids, expected, "{view}");
            assert_eq!(
                cat.query_snapshot(&q, None).ids,
                expected,
                "{view}: uncached agrees"
            );
        }
        // Uncached non-smart queries still respect the cap...
        let mut folder = sidebar_query("all");
        folder.folder = Some(FolderId(1));
        assert!(cat.try_query_snapshot_sync(&folder, 1).is_none());
        // ...build lazily (no lookup sort on the caller) and land in the recent-query cache.
        let fresh = cat.try_query_snapshot_sync(&folder, 2).expect("within cap");
        assert_eq!(fresh.ids, vec![30, 10]);
        assert_eq!(fresh.index_of(ItemId(10)), Some(1));
        let again = cat
            .try_query_snapshot_sync(&folder, 0)
            .expect("cached folder");
        assert!(Arc::ptr_eq(&fresh, &again));
        // Random shuffles are never cached.
        let mut shuffled = sidebar_query("all");
        shuffled.sort_key = SortKey::Random(3);
        let _ = cat.try_query_snapshot_sync(&shuffled, 10);
        assert!(cat.try_query_snapshot_sync(&shuffled, 0).is_none());
    }

    #[test]
    fn extra_smart_view_sorts_never_evict_the_defaults() {
        let cat = smart_view_catalog();
        cat.prewarm_smart_views();
        let sorts = [
            SortKey::Name,
            SortKey::SizeBytes,
            SortKey::Rating,
            SortKey::ModifiedAt,
        ];
        for kind in [
            SmartViewKind::Trash,
            SmartViewKind::Favorites,
            SmartViewKind::Untagged,
        ] {
            for sort in sorts {
                for dir in [SortDir::Asc, SortDir::Desc] {
                    let q = FastCatalog::smart_view_query((kind, sort, dir));
                    assert!(cat.try_query_snapshot_sync(&q, usize::MAX).is_some());
                }
            }
        }
        for key in DEFAULT_SMART_VIEW_KEYS {
            assert!(
                cat.has_cached_smart_view(key),
                "{key:?} survived sort cycling"
            );
        }
        let extras = cat
            .smart_view_snapshot_cache
            .lock()
            .unwrap()
            .keys()
            .filter(|k| !DEFAULT_SMART_VIEW_KEYS.contains(k))
            .count();
        assert!(extras <= MAX_EXTRA_SMART_VIEW_ENTRIES);
    }

    #[test]
    fn mutations_invalidate_exactly_the_smart_views_they_change() {
        let mut cat = smart_view_catalog();
        cat.prewarm_smart_views();
        let all = SmartViewKind::All;
        let key = |kind| (kind, SortKey::CreatedAt, SortDir::Desc);
        let mut folder = sidebar_query("all");
        folder.folder = Some(FolderId(1));
        let warm_folder = |cat: &FastCatalog| {
            cat.try_query_snapshot_sync(&folder, usize::MAX);
            assert!(cat.try_query_snapshot_sync(&folder, 0).is_some());
        };

        // Favourite: only Favorites (and recent queries) go stale.
        warm_folder(&cat);
        cat.set_favorite(&[ItemId(20)], true);
        assert!(!cat.has_cached_smart_view(key(SmartViewKind::Favorites)));
        assert!(cat.has_cached_smart_view(key(all)));
        assert!(cat.has_cached_smart_view(key(SmartViewKind::Trash)));
        assert!(
            cat.try_query_snapshot_sync(&folder, 0).is_none(),
            "recent queries cleared"
        );
        assert_eq!(sync_ids(&cat, &sidebar_query("favorites")), vec![20, 10]);
        cat.set_favorite(&[ItemId(20)], false);
        assert_eq!(sync_ids(&cat, &sidebar_query("favorites")), vec![10]);

        // Trash / restore: every view changes.
        cat.prewarm_smart_views();
        cat.set_trashed(&[ItemId(10)], true);
        assert!(
            DEFAULT_SMART_VIEW_KEYS
                .iter()
                .all(|&k| !cat.has_cached_smart_view(k))
        );
        assert_eq!(sync_ids(&cat, &sidebar_query("all")), vec![30, 20]);
        assert_eq!(
            sync_ids(&cat, &sidebar_query("favorites")),
            Vec::<u32>::new()
        );
        assert_eq!(sync_ids(&cat, &sidebar_query("trash")), vec![40, 10]);
        cat.set_trashed(&[ItemId(10)], false);
        for (view, expected) in VIEWS {
            assert_eq!(
                sync_ids(&cat, &sidebar_query(view)),
                expected,
                "{view} after restore"
            );
        }

        // Tags: Untagged only.
        cat.prewarm_smart_views();
        cat.add_tag(&[ItemId(20)], TagId(9));
        assert!(!cat.has_cached_smart_view(key(SmartViewKind::Untagged)));
        assert!(cat.has_cached_smart_view(key(all)));
        assert_eq!(sync_ids(&cat, &sidebar_query("untagged")), vec![30]);
        cat.remove_tag(&[ItemId(20)], TagId(9));
        assert_eq!(sync_ids(&cat, &sidebar_query("untagged")), vec![30, 20]);

        // Filing: Unsorted and folder snapshots.
        cat.prewarm_smart_views();
        warm_folder(&cat);
        cat.add_to_folder(&[ItemId(20)], FolderId(1));
        assert!(!cat.has_cached_smart_view(key(SmartViewKind::Unsorted)));
        assert!(cat.has_cached_smart_view(key(SmartViewKind::Untagged)));
        assert_eq!(
            sync_ids(&cat, &sidebar_query("unsorted")),
            Vec::<u32>::new()
        );
        assert_eq!(sync_ids(&cat, &folder), vec![30, 20, 10]);

        // Ratings bump modified_at and rating: Recent (ModifiedAt), Rating-sorted views, and
        // recent queries invalidate; unaffected CreatedAt / Name smart views stay cached.
        cat.prewarm_smart_views();
        warm_folder(&cat);
        let rating_key = (SmartViewKind::All, SortKey::Rating, SortDir::Desc);
        let name_key = (SmartViewKind::All, SortKey::Name, SortDir::Asc);
        let rating_q = FastCatalog::smart_view_query(rating_key);
        let name_q = FastCatalog::smart_view_query(name_key);
        assert!(cat.try_query_snapshot_sync(&rating_q, usize::MAX).is_some());
        assert!(cat.try_query_snapshot_sync(&name_q, usize::MAX).is_some());
        cat.set_ratings_batch(&[(ItemId(10), 5)], 1_000);
        for k in DEFAULT_SMART_VIEW_KEYS {
            if k.1 == SortKey::ModifiedAt {
                assert!(!cat.has_cached_smart_view(k), "{k:?} should invalidate");
            } else {
                assert!(cat.has_cached_smart_view(k), "{k:?} should stay cached");
            }
        }
        assert!(!cat.has_cached_smart_view(rating_key));
        assert!(cat.has_cached_smart_view(name_key));
        assert!(
            cat.try_query_snapshot_sync(&folder, 0).is_none(),
            "recent queries cleared"
        );
        assert_eq!(sync_ids(&cat, &sidebar_query("recent")), vec![10, 20, 30]);
        assert_eq!(sync_ids(&cat, &rating_q), vec![10, 30, 20]);

        // Removal drops the items from every view.
        cat.prewarm_smart_views();
        cat.remove_items(&[ItemId(30), ItemId(40)]);
        assert_eq!(sync_ids(&cat, &sidebar_query("all")), vec![20, 10]);
        assert_eq!(sync_ids(&cat, &sidebar_query("trash")), Vec::<u32>::new());
    }

    #[test]
    fn reposition_permutation_matches_full_sort_and_reuses_capacity() {
        let mut keys: Vec<i64> = (0..128).map(|i| (i * 37) % 53).collect();
        let cmp = |keys: &[i64], a: u32, b: u32| {
            keys[b as usize]
                .cmp(&keys[a as usize])
                .then_with(|| b.cmp(&a))
        };
        let full_sorted = |keys: &[i64]| {
            let mut v: Vec<u32> = (0..keys.len() as u32).collect();
            v.sort_unstable_by(|&a, &b| cmp(keys, a, b));
            v
        };
        let mut perm = full_sorted(&keys);
        let orig_ptr = perm.as_ptr();
        let orig_cap = perm.capacity();

        // Single slot moved to front, middle, back, and kept in place (K = 1, zero realloc).
        for &(slot, new_key) in &[(42usize, 10_000i64), (42, 25), (42, -100), (42, -100)] {
            keys[slot] = new_key;
            let mut touched = vec![slot as u32];
            reposition_permutation(&mut perm, &mut touched, |a, b| cmp(&keys, a, b));
            assert_eq!(perm, full_sorted(&keys));
            assert_eq!(perm.as_ptr(), orig_ptr, "zero reallocation on K=1");
            assert_eq!(perm.capacity(), orig_cap);
        }

        // Small batch (<= 8) with duplicates, ties, front/middle/back placements.
        for &(slot, new_key) in &[(0usize, 999), (5, 25), (17, -500), (127, 999)] {
            keys[slot] = new_key;
        }
        let mut touched = vec![17, 0, 5, 17, 127, 0];
        reposition_permutation(&mut perm, &mut touched, |a, b| cmp(&keys, a, b));
        assert_eq!(perm, full_sorted(&keys));
        assert_eq!(perm.as_ptr(), orig_ptr, "zero reallocation on small batch");

        // Medium batch (> 8, still < N/16 when N=256) exercises the RoaringBitmap retain path.
        let mut keys256: Vec<i64> = (0..256).map(|i| (i * 19) % 41).collect();
        let mut perm256 = full_sorted(&keys256);
        let orig_ptr256 = perm256.as_ptr();
        let mut touched256 = Vec::new();
        for s in (0..12u32).map(|k| k * 21) {
            keys256[s as usize] = if s % 2 == 0 { 500 - i64::from(s) } else { -10 };
            touched256.push(s);
            touched256.push(s); // intentional duplicate
        }
        reposition_permutation(&mut perm256, &mut touched256, |a, b| cmp(&keys256, a, b));
        assert_eq!(perm256, full_sorted(&keys256));
        assert_eq!(
            perm256.as_ptr(),
            orig_ptr256,
            "zero reallocation on bitmap path"
        );

        // Bulk edit (K * 16 >= N) falls back to full parallel sort and still matches.
        let mut bulk = Vec::new();
        for s in 0..16u32 {
            keys[s as usize] = 42 - i64::from(s);
            bulk.push(s);
        }
        reposition_permutation(&mut perm, &mut bulk, |a, b| cmp(&keys, a, b));
        assert_eq!(perm, full_sorted(&keys));

        // Edge cases: empty touched, empty perm, 1-element perm.
        let mut empty_perm: Vec<u32> = Vec::new();
        reposition_permutation(&mut empty_perm, &mut vec![0], |a, b| a.cmp(&b));
        assert!(empty_perm.is_empty());
        let mut single_perm = vec![0];
        reposition_permutation(&mut single_perm, &mut vec![0], |a, b| a.cmp(&b));
        assert_eq!(single_perm, vec![0]);
        reposition_permutation(&mut perm, &mut Vec::new(), |a, b| cmp(&keys, a, b));
        assert_eq!(perm, full_sorted(&keys));
    }

    #[test]
    fn incremental_resorts_match_fresh_build_from_conn_bit_for_bit() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("mem db");
        phoenix_db::schema::configure_connection(&conn).expect("cfg");
        phoenix_db::schema::run_migrations(&mut conn).expect("migrate");

        // 64 items with intentional ties in created_at_ms, modified_at_ms, rating, and name.
        for id in 1..=64i64 {
            let created = ((id - 1) / 4) * 100;
            let modified = ((id * 5) % 16) * 50;
            let rating = (id * 3) % 6;
            let name = format!("Item_{:02}", (id * 7) % 20);
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, rating)
                 VALUES (?1, ?2, ?3, 'jpg', 'image', ?4, ?5, ?6)",
                rusqlite::params![id, format!("E{id}"), name, created, modified, rating],
            )
            .unwrap();
        }
        let mut cat = FastCatalog::build_from_conn(&conn).expect("build");

        let assert_parity = |conn: &rusqlite::Connection, cat: &FastCatalog, step: &str| {
            let fresh = FastCatalog::build_from_conn(conn).expect("fresh build");
            assert_eq!(
                cat.by_modified_desc, fresh.by_modified_desc,
                "{step}: by_modified_desc mismatch"
            );
            assert_eq!(
                cat.by_rating_desc, fresh.by_rating_desc,
                "{step}: by_rating_desc mismatch"
            );
            assert_eq!(
                cat.by_name_asc, fresh.by_name_asc,
                "{step}: by_name_asc mismatch"
            );
            assert_eq!(cat.by_rating, fresh.by_rating, "{step}: by_rating mismatch");
            assert_eq!(cat.has_url, fresh.has_url, "{step}: has_url mismatch");
            assert_eq!(cat.has_note, fresh.has_note, "{step}: has_note mismatch");
        };
        assert_parity(&conn, &cat, "initial");

        // 1. touch_modified: newer stamp + ties + duplicate IDs (incremental path: K=3, 3*16 < 64).
        let touch_ids = [ItemId(5), ItemId(40), ItemId(12), ItemId(5)];
        for id in touch_ids {
            conn.execute(
                "UPDATE items SET modified_at_ms = ?1 WHERE id = ?2",
                rusqlite::params![5_000i64, i64::from(id.0)],
            )
            .unwrap();
        }
        cat.touch_modified(&touch_ids, 5_000);
        assert_parity(&conn, &cat, "touch_modified newer");

        // 2. touch_modified: older Undo stamp landing in the middle/tail (incremental path).
        let undo_ids = [ItemId(40), ItemId(12)];
        for id in undo_ids {
            conn.execute(
                "UPDATE items SET modified_at_ms = ?1 WHERE id = ?2",
                rusqlite::params![150i64, i64::from(id.0)],
            )
            .unwrap();
        }
        cat.touch_modified(&undo_ids, 150);
        assert_parity(&conn, &cat, "touch_modified older undo");

        // 3. set_ratings_batch: single rating up, ties on created_at_ms, and duplicate ID.
        let rate_pairs = [(ItemId(1), 5), (ItemId(2), 5), (ItemId(1), 4)];
        for &(id, r) in &rate_pairs {
            conn.execute(
                "UPDATE items SET rating = ?1, modified_at_ms = ?2 WHERE id = ?3",
                rusqlite::params![i64::from(r), 6_000i64, i64::from(id.0)],
            )
            .unwrap();
        }
        cat.set_ratings_batch(&rate_pairs, 6_000);
        assert_parity(&conn, &cat, "set_ratings_batch incremental with dup");

        // 4. set_ratings_batch: rating down to 0 with older Undo stamp.
        let rate_undo = [(ItemId(2), 0)];
        conn.execute(
            "UPDATE items SET rating = 0, modified_at_ms = 25 WHERE id = 2",
            [],
        )
        .unwrap();
        cat.set_ratings_batch(&rate_undo, 25);
        assert_parity(&conn, &cat, "set_ratings_batch older undo");

        // 5. apply_text_batch(Name): rename to front, tie an existing name, rename to back.
        let name_pairs = [
            (ItemId(33), Some("000_alpha".to_string())),
            (ItemId(15), Some("ITEM_05".to_string())),
            (ItemId(7), Some("zzz_omega".to_string())),
        ];
        for (id, name) in &name_pairs {
            conn.execute(
                "UPDATE items SET name = ?1, modified_at_ms = ?2 WHERE id = ?3",
                rusqlite::params![name.as_deref().unwrap(), 7_000i64, i64::from(id.0)],
            )
            .unwrap();
        }
        cat.apply_text_batch(TextField::Name, &name_pairs, 7_000);
        assert_parity(&conn, &cat, "apply_text_batch Name incremental");

        // 6. apply_text_batch(Name): case-only rename with older stamp (name_lower unchanged).
        let case_pairs = [(ItemId(33), Some("000_ALPHA".to_string()))];
        conn.execute(
            "UPDATE items SET name = '000_ALPHA', modified_at_ms = 50 WHERE id = 33",
            [],
        )
        .unwrap();
        cat.apply_text_batch(TextField::Name, &case_pairs, 50);
        assert_parity(&conn, &cat, "apply_text_batch Name case-only undo");

        // 7. apply_text_batch(Url / Note): set and clear with older & newer stamps.
        let url_pairs = [(ItemId(10), Some("https://example.com".to_string()))];
        conn.execute(
            "UPDATE items SET url = 'https://example.com', modified_at_ms = 8_000 WHERE id = 10",
            [],
        )
        .unwrap();
        cat.apply_text_batch(TextField::Url, &url_pairs, 8_000);
        assert_parity(&conn, &cat, "apply_text_batch Url");

        let note_pairs = [(ItemId(11), Some("hello note".to_string()))];
        conn.execute(
            "UPDATE items SET annotation = 'hello note', modified_at_ms = 10 WHERE id = 11",
            [],
        )
        .unwrap();
        cat.apply_text_batch(TextField::Note, &note_pairs, 10);
        assert_parity(&conn, &cat, "apply_text_batch Note undo");

        // 8. Bulk edits (K * 16 >= N: 10 items on N=64) trigger fallback for all three permutations.
        let bulk_rates: Vec<(ItemId, u8)> = (1..=10).map(|i| (ItemId(i), (i % 6) as u8)).collect();
        for &(id, r) in &bulk_rates {
            conn.execute(
                "UPDATE items SET rating = ?1, modified_at_ms = 9_000 WHERE id = ?2",
                rusqlite::params![i64::from(r), i64::from(id.0)],
            )
            .unwrap();
        }
        cat.set_ratings_batch(&bulk_rates, 9_000);
        assert_parity(&conn, &cat, "set_ratings_batch bulk fallback");

        let bulk_names: Vec<(ItemId, Option<String>)> = (20..=30)
            .map(|i| (ItemId(i), Some(format!("bulk_{:02}", 40 - i))))
            .collect();
        for (id, name) in &bulk_names {
            conn.execute(
                "UPDATE items SET name = ?1, modified_at_ms = 400 WHERE id = ?2",
                rusqlite::params![name.as_deref().unwrap(), i64::from(id.0)],
            )
            .unwrap();
        }
        cat.apply_text_batch(TextField::Name, &bulk_names, 400);
        assert_parity(&conn, &cat, "apply_text_batch Name bulk fallback");
    }

    #[test]
    fn metadata_edits_preserve_unaffected_smart_views_and_invalidate_affected_ones() {
        let mut cat = smart_view_catalog();
        let created_defaults: Vec<SmartViewKey> = DEFAULT_SMART_VIEW_KEYS
            .iter()
            .copied()
            .filter(|k| k.1 == SortKey::CreatedAt)
            .collect();
        assert_eq!(created_defaults.len(), 5);
        let recent_key = (SmartViewKind::All, SortKey::ModifiedAt, SortDir::Desc);
        let mod_asc_key = (SmartViewKind::All, SortKey::ModifiedAt, SortDir::Asc);
        let rating_desc_key = (SmartViewKind::All, SortKey::Rating, SortDir::Desc);
        let rating_asc_key = (SmartViewKind::All, SortKey::Rating, SortDir::Asc);
        let name_asc_key = (SmartViewKind::All, SortKey::Name, SortDir::Asc);
        let size_desc_key = (SmartViewKind::All, SortKey::SizeBytes, SortDir::Desc);

        let warm_all = |cat: &FastCatalog| {
            cat.prewarm_smart_views();
            for key in [
                mod_asc_key,
                rating_desc_key,
                rating_asc_key,
                name_asc_key,
                size_desc_key,
            ] {
                let q = FastCatalog::smart_view_query(key);
                assert!(cat.try_query_snapshot_sync(&q, usize::MAX).is_some());
                assert!(cat.has_cached_smart_view(key));
            }
        };

        // 1. touch_modified: only ModifiedAt smart views + query_snapshot_cache invalidate.
        warm_all(&cat);
        let mut folder_q = sidebar_query("all");
        folder_q.folder = Some(FolderId(1));
        assert!(cat.try_query_snapshot_sync(&folder_q, usize::MAX).is_some());
        cat.touch_modified(&[ItemId(10)], 900);
        assert!(!cat.has_cached_smart_view(recent_key));
        assert!(!cat.has_cached_smart_view(mod_asc_key));
        assert!(cat.try_query_snapshot_sync(&folder_q, 0).is_none());
        for &k in &created_defaults {
            assert!(cat.has_cached_smart_view(k), "touch_modified kept {k:?}");
        }
        assert!(cat.has_cached_smart_view(rating_desc_key));
        assert!(cat.has_cached_smart_view(rating_asc_key));
        assert!(cat.has_cached_smart_view(name_asc_key));
        assert!(cat.has_cached_smart_view(size_desc_key));

        // 2. set_ratings_batch: ModifiedAt + Rating smart views + min_rating query invalidate.
        warm_all(&cat);
        let mut rated_q = sidebar_query("all");
        rated_q.filter.min_rating = Some(4);
        assert_eq!(sync_ids(&cat, &rated_q), Vec::<u32>::new());
        assert!(cat.try_query_snapshot_sync(&rated_q, 0).is_some());
        cat.set_ratings_batch(&[(ItemId(20), 5)], 1_000);
        assert!(!cat.has_cached_smart_view(recent_key));
        assert!(!cat.has_cached_smart_view(mod_asc_key));
        assert!(!cat.has_cached_smart_view(rating_desc_key));
        assert!(!cat.has_cached_smart_view(rating_asc_key));
        assert!(cat.try_query_snapshot_sync(&rated_q, 0).is_none());
        for &k in &created_defaults {
            assert!(cat.has_cached_smart_view(k), "set_ratings_batch kept {k:?}");
        }
        assert!(cat.has_cached_smart_view(name_asc_key));
        assert!(cat.has_cached_smart_view(size_desc_key));
        assert_eq!(sync_ids(&cat, &rated_q), vec![20]);
        assert_eq!(
            sync_ids(&cat, &FastCatalog::smart_view_query(rating_desc_key)),
            vec![20, 30, 10]
        );

        // 3. apply_text_batch(Name): ModifiedAt + Name smart views + short-search query invalidate.
        warm_all(&cat);
        let mut short_q = sidebar_query("all");
        short_q.search = "z".into();
        assert_eq!(sync_ids(&cat, &short_q), Vec::<u32>::new());
        assert!(cat.try_query_snapshot_sync(&short_q, 0).is_some());
        cat.apply_text_batch(
            TextField::Name,
            &[(ItemId(10), Some("zz".to_string()))],
            1_100,
        );
        assert!(!cat.has_cached_smart_view(recent_key));
        assert!(!cat.has_cached_smart_view(mod_asc_key));
        assert!(!cat.has_cached_smart_view(name_asc_key));
        assert!(cat.try_query_snapshot_sync(&short_q, 0).is_none());
        for &k in &created_defaults {
            assert!(cat.has_cached_smart_view(k), "Name edit kept {k:?}");
        }
        assert!(cat.has_cached_smart_view(rating_desc_key));
        assert!(cat.has_cached_smart_view(size_desc_key));
        assert_eq!(sync_ids(&cat, &short_q), vec![10]);
        assert_eq!(
            sync_ids(&cat, &FastCatalog::smart_view_query(name_asc_key)),
            vec![20, 30, 10]
        );

        // 4. apply_text_batch(Url / Note): ModifiedAt + query_snapshot_cache invalidate;
        //    CreatedAt, Rating, Name, SizeBytes smart views all stay cached.
        warm_all(&cat);
        let mut url_q = sidebar_query("all");
        url_q.extra.has_url = Some(true);
        assert_eq!(sync_ids(&cat, &url_q), Vec::<u32>::new());
        assert!(cat.try_query_snapshot_sync(&url_q, 0).is_some());
        cat.apply_text_batch(
            TextField::Url,
            &[(ItemId(30), Some("https://phoenix.example".to_string()))],
            1_200,
        );
        assert!(!cat.has_cached_smart_view(recent_key));
        assert!(!cat.has_cached_smart_view(mod_asc_key));
        assert!(cat.try_query_snapshot_sync(&url_q, 0).is_none());
        for &k in &created_defaults {
            assert!(cat.has_cached_smart_view(k), "Url edit kept {k:?}");
        }
        assert!(cat.has_cached_smart_view(rating_desc_key));
        assert!(cat.has_cached_smart_view(name_asc_key));
        assert!(cat.has_cached_smart_view(size_desc_key));
        assert_eq!(sync_ids(&cat, &url_q), vec![30]);

        warm_all(&cat);
        let mut note_q = sidebar_query("all");
        note_q.extra.has_note = Some(true);
        assert_eq!(sync_ids(&cat, &note_q), Vec::<u32>::new());
        assert!(cat.try_query_snapshot_sync(&note_q, 0).is_some());
        cat.apply_text_batch(
            TextField::Note,
            &[(ItemId(20), Some("my note".to_string()))],
            1_300,
        );
        assert!(!cat.has_cached_smart_view(recent_key));
        assert!(!cat.has_cached_smart_view(mod_asc_key));
        assert!(cat.try_query_snapshot_sync(&note_q, 0).is_none());
        for &k in &created_defaults {
            assert!(cat.has_cached_smart_view(k), "Note edit kept {k:?}");
        }
        assert!(cat.has_cached_smart_view(rating_desc_key));
        assert!(cat.has_cached_smart_view(name_asc_key));
        assert!(cat.has_cached_smart_view(size_desc_key));
        assert_eq!(sync_ids(&cat, &note_q), vec![20]);
    }

    #[test]
    fn random_sort_with_limit_matches_full_random_sort() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("mem db");
        phoenix_db::schema::configure_connection(&conn).expect("cfg");
        phoenix_db::schema::run_migrations(&mut conn).expect("migrate");
        for id in 1..=200i64 {
            conn.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                 VALUES (?1, ?2, ?3, 'jpg', 'image', ?1, ?1)",
                rusqlite::params![id, format!("E{id}"), format!("n{id}")],
            )
            .unwrap();
        }
        let cat = FastCatalog::build_from_conn(&conn).expect("build");
        for seed in [0u64, 1, 42, 0xdead_beef_cafe_babe] {
            for dir in [SortDir::Asc, SortDir::Desc] {
                let mut q = sidebar_query("all");
                q.sort_key = SortKey::Random(seed);
                q.sort_dir = dir;
                let full = cat.query_snapshot(&q, None).ids;
                assert_eq!(full.len(), 200);
                for limit in [0, 1, 10, 50, 199, 200, 500] {
                    let page = cat.query_first_page_ids(&q, None, limit);
                    let expected = &full[..limit.min(full.len())];
                    assert_eq!(
                        page, expected,
                        "seed={seed} dir={dir:?} limit={limit} mismatch"
                    );
                }
            }
        }
    }

    /// Release-mode timing of the uncached 1.5M-item paths (`cargo test --release -p
    /// phoenix-desktop -- --ignored smart_view_timing --nocapture`).
    #[test]
    #[ignore = "benchmark; run in release with --ignored"]
    fn smart_view_timing_on_1_5m_items() {
        const N: u32 = 1_500_000;
        let mut cat = FastCatalog::default();
        cat.ids = (1..=N).collect();
        cat.id_to_slot = (0..N).map(|s| (s + 1, s)).collect();
        cat.dims = vec![(100, 100); N as usize];
        cat.created_at_ms = (0..N).map(|s| i64::from((s * 7_919) % N)).collect();
        cat.modified_at_ms = cat.created_at_ms.clone();
        cat.size_bytes = vec![1; N as usize];
        cat.rating = vec![0; N as usize];
        cat.name_lower = (0..N)
            .map(|s| format!("img_{:08x}.jpg", s.wrapping_mul(2_654_435_761)))
            .collect();
        cat.active = (0..N).collect();
        // Unsorted: every third item; Untagged: 300k.
        cat.unsorted = (0..N).step_by(3).collect();
        cat.untagged = (0..N).step_by(5).collect();
        let mut perm: Vec<u32> = (0..N).collect();
        let created = &cat.created_at_ms;
        perm.sort_unstable_by(|&a, &b| created[b as usize].cmp(&created[a as usize]));
        cat.by_created_desc = perm.clone();
        cat.by_modified_desc = perm;

        let time = |label: &str, f: &dyn Fn() -> usize| {
            let t = std::time::Instant::now();
            let n = f();
            eprintln!(
                "{label:<44} {n:>9} items  {:>8.3} ms",
                t.elapsed().as_secs_f64() * 1e3
            );
        };
        time("uncached All (1.5M) build", &|| {
            cat.build_snapshot(&sidebar_query("all"), None).len()
        });
        time("uncached Unsorted (500k) build", &|| {
            cat.build_snapshot(&sidebar_query("unsorted"), None).len()
        });
        time("uncached Untagged (300k) build", &|| {
            cat.build_snapshot(&sidebar_query("untagged"), None).len()
        });
        cat.by_rating[1] = (0..250_000).collect();
        let mut q250 = sidebar_query("all");
        q250.filter.min_rating = Some(1);
        time("uncached 250k filter build (sync cap)", &|| {
            cat.build_snapshot(&q250, None).len()
        });
        // Worst cases near the sync cap: sparse scan over the permutation, and the selective
        // (< 10% of the catalog) path that sorts matched slots directly.
        cat.by_kind
            .insert(MediaKind::Image, (0..N).step_by(6).collect());
        let mut sparse = sidebar_query("all");
        sparse.filter.kinds = vec![MediaKind::Image];
        time("uncached sparse 250k scan (sync cap)", &|| {
            cat.build_snapshot(&sparse, None).len()
        });
        cat.by_kind
            .insert(MediaKind::Video, (0..N).step_by(11).collect());
        let mut selective = sidebar_query("all");
        selective.filter.kinds = vec![MediaKind::Video];
        time("uncached selective 136k created sort", &|| {
            cat.build_snapshot(&selective, None).len()
        });
        selective.sort_key = SortKey::Name;
        selective.sort_dir = SortDir::Asc;
        time("uncached selective 136k name sort", &|| {
            cat.build_snapshot(&selective, None).len()
        });
        let big = cat.build_snapshot(&sidebar_query("all"), None);
        time("1.5M id lookup sort", &|| {
            big.ensure_lookup();
            big.len()
        });
        let t = std::time::Instant::now();
        let warmed = cat.prewarm_smart_views();
        eprintln!(
            "{:<44} {:>9} views  {:>8.3} ms",
            "prewarm all 6 smart views (parallel)",
            warmed.len(),
            t.elapsed().as_secs_f64() * 1e3
        );
        time("cached All hit", &|| {
            cat.try_query_snapshot_sync(&sidebar_query("all"), 0)
                .map_or(0, |s| s.len())
        });
        time("cached Unsorted hit", &|| {
            cat.try_query_snapshot_sync(&sidebar_query("unsorted"), 0)
                .map_or(0, |s| s.len())
        });
    }

    #[test]
    fn catalog_prealloc_capacity_hint_clamps_sparse_ids_and_seeks_pk() {
        assert_eq!(clamp_catalog_prealloc_capacity(-5), 0);
        assert_eq!(clamp_catalog_prealloc_capacity(0), 0);
        assert_eq!(clamp_catalog_prealloc_capacity(12_345), 12_345);
        assert_eq!(
            clamp_catalog_prealloc_capacity(MAX_CATALOG_PREALLOC_CAPACITY as i64),
            MAX_CATALOG_PREALLOC_CAPACITY
        );
        assert_eq!(
            clamp_catalog_prealloc_capacity(50_000_000),
            MAX_CATALOG_PREALLOC_CAPACITY
        );
        assert_eq!(
            clamp_catalog_prealloc_capacity(i64::MAX),
            MAX_CATALOG_PREALLOC_CAPACITY
        );

        let mut conn = rusqlite::Connection::open_in_memory().expect("open");
        phoenix_db::schema::configure_connection(&conn).expect("configure");
        phoenix_db::schema::run_migrations(&mut conn).expect("migrate");

        // Verify `SELECT COALESCE(MAX(id), 0) FROM items` is a PK seek (no table scan).
        let plan: String = conn
            .prepare("EXPLAIN QUERY PLAN SELECT COALESCE(MAX(id), 0) FROM items")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan.contains("SEARCH items") && !plan.contains("SCAN items"),
            "expected O(1) PK seek for MAX(id), got: {plan}"
        );

        // Empty DB builds cleanly with 0 items.
        let empty = FastCatalog::build_from_conn(&conn).expect("empty catalog");
        assert!(empty.ids.is_empty());

        // Sparse rowid builds cleanly without losing items.
        conn.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
             VALUES (10000, 'E10000', 'sparse', 'png', 'image', 100, 100)",
            [],
        )
        .expect("insert sparse item");
        let sparse = FastCatalog::build_from_conn(&conn).expect("sparse catalog");
        assert_eq!(sparse.ids, vec![10_000]);
    }

    #[test]
    fn remove_assignments_marks_exactly_the_items_left_without_any_tag() {
        const N: u32 = 300;
        let mut cat = FastCatalog {
            ids: (1..=N).collect(),
            id_to_slot: (0..N).map(|slot| (slot + 1, slot)).collect(),
            active: (0..N).collect(),
            ..FastCatalog::default()
        };
        for id in 1..=N {
            let item = ItemId(id);
            cat.add_tag(&[item], TagId(id % 7));
            if id % 3 == 0 {
                cat.add_tag(&[item], TagId(10 + id % 5));
            }
            if id % 4 == 0 {
                cat.add_suggestion(item, TagId(20 + id % 2));
            }
        }
        assert!(cat.untagged.is_empty());

        // Remove a mix of confirmed, suggested and absent pairs, some for the same item, plus
        // ids the catalog does not know.
        let mut removals = Vec::new();
        for id in 1..=N + 5 {
            removals.push((ItemId(id), TagId(id % 7)));
            if id % 2 == 0 {
                removals.push((ItemId(id), TagId(10 + id % 5)));
            }
            if id % 8 == 0 {
                removals.push((ItemId(id), TagId(20 + id % 2)));
            }
            removals.push((ItemId(id), TagId(99)));
        }
        cat.remove_assignments(removals);

        let expected: RoaringBitmap = (0..N)
            .filter(|&slot| {
                !cat.by_tag
                    .values()
                    .chain(cat.by_suggested_tag.values())
                    .any(|bm| bm.contains(slot))
            })
            .collect();
        assert!(!expected.is_empty());
        assert!(expected.len() < u64::from(N));
        assert_eq!(cat.untagged, expected);

        // Item 3 still carries tag 13, so removing a tag it lacks leaves the set unchanged.
        let before = cat.untagged.clone();
        cat.remove_assignments([(ItemId(3), TagId(99))]);
        assert_eq!(cat.untagged, before);
        cat.remove_assignments(std::iter::empty());
        assert_eq!(cat.untagged, before);
    }

    #[test]
    fn hierarchical_tags_match_between_fast_catalog_and_sql_fallback_across_edits_and_locks() {
        use phoenix_core::{
            EagleId, Folder, FolderId, Item, MediaKind, Provenance, TagAssignment, TagPredicate,
        };
        use phoenix_db::PhoenixDb;
        use phoenix_db::folders::FolderRepository;
        use phoenix_db::items::ItemRepository;
        use phoenix_db::tags::TagRepository;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("library.db");
        let (lighting, studio, rim, natural, other);
        {
            let mut db = PhoenixDb::open(&db_path).expect("open");
            db.upsert_folders_batch(&[
                Folder {
                    id: FolderId(1),
                    eagle_id: Some(EagleId("PUB001".into())),
                    parent_id: None,
                    name: "Public".into(),
                    description: None,
                    tags: vec![],
                    modified_at_ms: 1,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 0,
                    eagle_extra_json: None,
                },
                Folder {
                    id: FolderId(2),
                    eagle_id: Some(EagleId("LOCK02".into())),
                    parent_id: None,
                    name: "Locked".into(),
                    description: None,
                    tags: vec![],
                    modified_at_ms: 1,
                    sort_order: 1,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 0,
                    eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
                },
            ])
            .expect("folders");
            lighting = phoenix_db::manage::create_tag(db.conn(), "lighting", None, None).unwrap();
            studio = phoenix_db::manage::create_tag(db.conn(), "studio", None, Some(lighting.id))
                .unwrap();
            rim = phoenix_db::manage::create_tag(db.conn(), "rim", None, Some(studio.id)).unwrap();
            natural = phoenix_db::manage::create_tag(db.conn(), "natural", None, Some(lighting.id))
                .unwrap();
            other = phoenix_db::manage::create_tag(db.conn(), "other", None, None).unwrap();

            let mk_item = |id: u32, name: &str, folder: FolderId| Item {
                id: ItemId(id),
                eagle_id: EagleId(format!("HTAG{id:06}")),
                name: name.into(),
                ext: "png".into(),
                kind: MediaKind::Image,
                size_bytes: 100,
                width: 100,
                height: 100,
                duration_ms: None,
                created_at_ms: i64::from(id) * 1000,
                modified_at_ms: i64::from(id) * 1000,
                rating: 0,
                content_rating: phoenix_core::ContentRating::Unrated,
                favourite: false,
                seen: true,
                trashed_at_ms: None,
                url: None,
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: vec![folder],
                tags: vec![],
                palettes: vec![],
                eagle_extra_json: None,
            };
            db.upsert_items_batch(&[
                mk_item(1, "direct_light", FolderId(1)),
                mk_item(2, "rim_public", FolderId(1)),
                mk_item(3, "natural_locked", FolderId(2)),
                mk_item(4, "other_public", FolderId(1)),
            ])
            .expect("items");
            let assign = |tag_id: TagId| TagAssignment {
                tag_id,
                suggested: false,
                provenance: Provenance {
                    source: "user".into(),
                    updated_at_ms: 1,
                    confidence_bps: None,
                },
            };
            db.assign_tag(ItemId(1), &assign(lighting.id)).unwrap();
            db.assign_tag(ItemId(2), &assign(rim.id)).unwrap();
            db.assign_tag(ItemId(3), &assign(natural.id)).unwrap();
            db.assign_tag(ItemId(4), &assign(other.id)).unwrap();
        }

        let lib = crate::library::LiveLibrary::open(&db_path).expect("live");
        let warm_catalog = |lib: &crate::library::LiveLibrary| {
            lib.spawn_catalog_build();
            let started = std::time::Instant::now();
            while !lib.is_catalog_ready() {
                assert!(started.elapsed() < std::time::Duration::from_secs(15));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let assert_parity = |query: &LiveQuery, expected: &[u32]| {
            // Cold SQLite fallback
            lib.drop_catalog();
            let mut sql_ids: Vec<u32> = lib
                .query_first_page(query, 50, None)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.id.0)
                .collect();
            sql_ids.sort_unstable();
            assert_eq!(sql_ids, expected, "SQL fallback mismatch for {query:?}");

            // Warm FastCatalog
            warm_catalog(&lib);
            let mut cat_ids: Vec<u32> = lib
                .query_first_page(query, 50, None)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.id.0)
                .collect();
            cat_ids.sort_unstable();
            assert_eq!(cat_ids, expected, "FastCatalog mismatch for {query:?}");
        };

        let q_pred = |pred: TagPredicate| LiveQuery {
            filter: phoenix_core::Filter {
                tags: vec![pred],
                ..phoenix_core::Filter::default()
            },
            ..LiveQuery::default()
        };
        let q_search = |s: &str| LiveQuery {
            search: s.to_string(),
            ..LiveQuery::default()
        };

        assert_parity(&q_pred(TagPredicate::Has(lighting.id)), &[1, 2, 3]);
        assert_parity(&q_pred(TagPredicate::Has(studio.id)), &[2]);
        assert_parity(&q_pred(TagPredicate::HasExact(lighting.id)), &[1]);
        assert_parity(&q_pred(TagPredicate::Not(lighting.id)), &[4]);
        assert_parity(&q_pred(TagPredicate::NotExact(lighting.id)), &[2, 3, 4]);
        assert_parity(
            &q_pred(TagPredicate::AnyOf(vec![studio.id, other.id])),
            &[2, 4],
        );
        assert_parity(&q_search("tag:lighting"), &[1, 2, 3]);
        assert_parity(&q_search("#studio"), &[2]);
        assert_parity(&q_search("exact_tag:lighting"), &[1]);
        assert_parity(&q_search("-tag:lighting"), &[4]);
        assert_parity(&q_search("-exact_tag:lighting"), &[2, 3, 4]);

        // Recursive counts respect locked folder exclusions in both cold SQL and warm catalog.
        lib.drop_catalog();
        let cold_unlocked = lib.tag_recursive_counts(&[]);
        let cold_locked = lib.tag_recursive_counts(&[FolderId(2)]);
        assert_eq!(cold_unlocked.get(&lighting.id).copied(), Some(3));
        assert_eq!(cold_locked.get(&lighting.id).copied(), Some(2));
        assert_eq!(cold_locked.get(&natural.id).copied(), None);

        warm_catalog(&lib);
        let warm_unlocked = lib.tag_recursive_counts(&[]);
        let warm_locked = lib.tag_recursive_counts(&[FolderId(2)]);
        assert_eq!(warm_unlocked, cold_unlocked);
        assert_eq!(warm_locked, cold_locked);

        // Incremental reparent on warm catalog: move `rim` out to root, then delete `studio`.
        lib.reparent_tag(rim.id, None).expect("reparent rim");
        let warm_after_move = lib.tag_recursive_counts(&[]);
        assert_eq!(warm_after_move.get(&lighting.id).copied(), Some(2));
        assert_eq!(warm_after_move.get(&studio.id).copied(), None);
        assert_eq!(warm_after_move.get(&rim.id).copied(), Some(1));

        // Verify parity after warm mutation vs fresh SQL rebuild.
        assert_parity(&q_pred(TagPredicate::Has(lighting.id)), &[1, 3]);
        assert_parity(&q_search("tag:lighting"), &[1, 3]);
    }

    #[test]
    fn fast_catalog_recursive_folds_handle_cycles_unlinked_keys_and_deep_chains() {
        // Folder cycle collapse + unlinked direct key + parent-only node.
        let mut cat = FastCatalog::default();
        cat.by_folder_direct
            .entry(FolderId(1))
            .or_default()
            .insert(10);
        cat.by_folder_direct
            .entry(FolderId(2))
            .or_default()
            .insert(20);
        cat.by_folder_direct
            .entry(FolderId(99))
            .or_default()
            .insert(99);
        cat.by_folder_direct
            .entry(FolderId(3))
            .or_default()
            .insert(30);
        cat.rebuild_recursive_folders(&[
            (FolderId(1), Some(FolderId(2))),
            (FolderId(2), Some(FolderId(1))),
            // Folder 4 is referenced only as a parent of 3.
            (FolderId(3), Some(FolderId(4))),
        ]);
        assert_eq!(
            cat.by_folder_recursive[&FolderId(1)]
                .iter()
                .collect::<Vec<_>>(),
            vec![10, 20]
        );
        assert_eq!(
            cat.by_folder_recursive[&FolderId(2)]
                .iter()
                .collect::<Vec<_>>(),
            vec![10, 20]
        );
        assert_eq!(
            cat.by_folder_recursive[&FolderId(4)]
                .iter()
                .collect::<Vec<_>>(),
            vec![30]
        );
        assert_eq!(
            cat.by_folder_recursive[&FolderId(99)]
                .iter()
                .collect::<Vec<_>>(),
            vec![99]
        );

        // Deep 15,000-level chains for both folders and tags without stack overflow.
        const DEPTH: u32 = 15_000;
        let mut deep = FastCatalog::default();
        deep.by_folder_direct
            .entry(FolderId(DEPTH))
            .or_default()
            .insert(7);
        let folder_links: Vec<(FolderId, Option<FolderId>)> = (1..=DEPTH)
            .map(|id| (FolderId(id), (id > 1).then_some(FolderId(id - 1))))
            .collect();
        deep.rebuild_recursive_folders(&folder_links);
        assert!(deep.by_folder_recursive[&FolderId(1)].contains(7));
        assert!(deep.by_folder_recursive[&FolderId(DEPTH)].contains(7));

        deep.by_tag.entry(TagId(DEPTH)).or_default().insert(8);
        let tag_links: Vec<(TagId, Option<TagId>)> = (1..=DEPTH)
            .map(|id| (TagId(id), (id > 1).then_some(TagId(id - 1))))
            .collect();
        deep.rebuild_recursive_tags(&tag_links);
        assert!(deep.by_tag_recursive[&TagId(1)].contains(8));
        assert!(deep.by_tag_recursive[&TagId(DEPTH)].contains(8));
    }

    #[test]
    fn shape_panoramic_parity_between_sql_fallback_and_fast_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("panoramic.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            let conn = db.conn();
            for (id, name, w, h) in [
                (1u32, "wide_16_9", 1920u32, 1080u32),
                (2, "classic_4_3", 1200, 900),
                (3, "square", 1000, 1000),
                (4, "portrait", 1000, 2500),
                (5, "exact_2_1", 2000, 1000),
                (6, "ultra_wide", 3840, 1200),
                (7, "big_pano", 80_000, 30_000),
                (8, "big_not_pano", 70_000, 40_000),
            ] {
                conn.execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms)
                     VALUES (?1, ?2, ?3, 'jpg', 'image', 100, ?4, ?5, ?1, ?1)",
                    rusqlite::params![id, format!("PANO{id:08}"), name, w, h],
                )
                .unwrap();
            }
        }

        let lib = crate::library::LiveLibrary::open(&db_path).unwrap();
        let warm_catalog = |lib: &crate::library::LiveLibrary| {
            lib.spawn_catalog_build();
            let started = std::time::Instant::now();
            while !lib.is_catalog_ready() {
                assert!(started.elapsed() < std::time::Duration::from_secs(15));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let assert_parity = |search: &str, expected: &[u32]| {
            let query = LiveQuery {
                search: search.to_string(),
                ..LiveQuery::default()
            };
            lib.drop_catalog();
            let mut sql_ids: Vec<u32> = lib
                .query_first_page(&query, 50, None)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.id.0)
                .collect();
            sql_ids.sort_unstable();
            assert_eq!(sql_ids, expected, "SQL fallback mismatch for `{search}`");

            warm_catalog(&lib);
            let mut cat_ids: Vec<u32> = lib
                .query_first_page(&query, 50, None)
                .unwrap()
                .items
                .into_iter()
                .map(|i| i.id.0)
                .collect();
            cat_ids.sort_unstable();
            assert_eq!(cat_ids, expected, "FastCatalog mismatch for `{search}`");
        };

        for expr in ["shape:panoramic", "shape:panorama", "shape:pano"] {
            assert_parity(expr, &[5, 6, 7]);
        }
        assert_parity("shape:landscape", &[1, 2, 5, 6, 7, 8]);
        assert_parity("shape:panoramic shape:portrait", &[4]);
        assert_parity("shape:portrait shape:pano", &[5, 6, 7]);
    }
}
