//! Authenticated desktop ranking for a paired phone. Lazily cache compact colour signatures,
//! never result records. SQLite reads run on the WAL reader pool, releasing the reader between
//! pages and before decoding.
//!
//! The cached signatures (item id, scaled dimensions, a palette-bin mask) only shortlist
//! candidates: the palettes of the shortlist are read afresh for every query, so a stale mask
//! costs ranking quality, never a wrong or stale result. The cache is dropped when the set of
//! active items changes ([`Token`]) or when the daemon itself writes something that can change
//! it. A commit that touches neither (the desktop's palette-key backfill, seen marks, ratings,
//! tag edits, settings) leaves it alone. A palette or size rewritten in place for an item that
//! keeps its swatch count is picked up when the index is next rebuilt. A palette that appears for an
//! existing item changes the palette row count, which is part of the fingerprint.
use crate::api::{self, ApiError, lock_db, read_db, sql_err};
use crate::state::DaemonState;
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use phoenix_core::{Item, ItemId, MediaKind};
use phoenix_db::items::ItemMedia;
use phoenix_media::similarity::{
    CandidateQuery, Descriptor, PaletteRow, REFINE_COUNT, RESULT_COUNT, describe_thumbnail,
    read_preview, refine_by_structure_limit, shortlist_by_palette_limit,
};
#[cfg(test)]
use phoenix_media::similarity::{refine_by_structure, shortlist_by_palette};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

/// Concurrent `/api/item/similar` searches allowed at once so rapid mobile swipes do not
/// immediately fail with 503 while a previous request unwinds.
pub(crate) const IMAGE_SEARCH_PERMITS: usize = 4;
const TIME_LIMIT: Duration = Duration::from_secs(25);
// A page has at most 4096 signatures (128 KiB). Keep at most 64 MiB per daemon.
// For even larger libraries, score the uncached tail in the same bounded pages.
const PAGE_SIZE: usize = 4096;
const MAX_PAGES: usize = 512;
const MAX_THUMBNAILS: usize = 2048;
struct Signature {
    id: u32,
    dims: (u16, u16),
    mask: u128,
}
/// A cheap fingerprint of the active set, read through indexes only: the newest item id (new
/// items), and the count and id sum of the trashed rows (trash and restore, which move items in
/// and out of the active set; the partial trashed index covers both).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Token {
    max_id: i64,
    trashed: i64,
    trashed_ids: i64,
}
/// What an index was built from: the active set as the other processes left it, and the
/// daemon's own writes that matter to it.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Version {
    token: Token,
    /// Rows of `item_palettes`: an item that gets its palette after it was cached (the desktop
    /// extracts palettes for imports later) changes it; the palette-key backfill, which only
    /// fills columns, does not.
    palette_rows: i64,
    local_writes: u64,
}
/// Signatures read so far, in item-id order. A cold build interrupted by a timeout or a
/// cancelled request keeps its pages (`complete` stays false), so the next search continues
/// where it stopped.
#[derive(Default)]
struct Index {
    pages: Vec<Vec<Signature>>,
    complete: bool,
    version: Version,
}
struct Preview {
    modified: std::time::SystemTime,
    len: u64,
    descriptor: (u64, Vec<u8>),
    last_used: u64,
}
#[derive(Default)]
pub(crate) struct Cache {
    index: Mutex<Option<Arc<Index>>>,
    metadata_changes: AtomicU64,
    /// `item_palettes` row count with the `data_version` it was read at: a count over millions
    /// of rows is only repeated after another process committed.
    palette_memo: Mutex<Option<(i64, i64)>>,
    previews: Mutex<HashMap<PathBuf, Preview>>,
    preview_tick: AtomicU64,
}
impl Cache {
    // Called while holding the connection, after a daemon write that leaves the active set,
    // dimensions and palettes alone (`count` is the number of rows it changed).
    pub(crate) fn metadata_write(&self, count: u64) {
        self.metadata_changes.fetch_add(count, Ordering::Relaxed);
    }
    fn version(&self, state: &DaemonState) -> Result<Version, ApiError> {
        let (data_version, local_writes) = {
            let db = lock_db(state)?;
            let conn = db.conn();
            let data_version: i64 = conn
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .map_err(sql_err("read image search version"))?;
            let local_writes = conn
                .total_changes()
                .saturating_sub(self.metadata_changes.load(Ordering::Relaxed));
            (data_version, local_writes)
        };
        // The palette count is memoised by `data_version` alone: only another process's commit
        // moves it, and the daemon's own palette writes (an upload) move `local_writes`, which
        // drops the index anyway. A batch edit leaves both alone, so a search during a batch
        // does not count millions of palette rows. Both the active-set token and any palette
        // recount run on the WAL reader pool without holding the exclusive writer mutex.
        let cached_palette_rows = match *self.palette_memo.lock().unwrap() {
            Some((at, rows)) if at == data_version => Some(rows),
            _ => None,
        };
        let db = read_db(state)?;
        let _view = if cached_palette_rows.is_none() {
            Some(api::snapshot(&db)?)
        } else {
            None
        };
        let token = db
            .conn()
            .query_row(
                "SELECT (SELECT coalesce(max(id),0) FROM items), count(*), coalesce(sum(id),0)
                 FROM items WHERE trashed_at_ms IS NOT NULL",
                [],
                |row| {
                    Ok(Token {
                        max_id: row.get(0)?,
                        trashed: row.get(1)?,
                        trashed_ids: row.get(2)?,
                    })
                },
            )
            .map_err(sql_err("read image search version"))?;
        let palette_rows = match cached_palette_rows {
            Some(rows) => rows,
            None => {
                let rows = db
                    .conn()
                    .query_row("SELECT count(*) FROM item_palettes", [], |row| row.get(0))
                    .map_err(sql_err("read image search version"))?;
                *self.palette_memo.lock().unwrap() = Some((data_version, rows));
                rows
            }
        };
        Ok(Version {
            token,
            palette_rows,
            local_writes,
        })
    }
    /// Publishes `index` for later searches unless the library changed under it.
    fn keep(&self, state: &DaemonState, index: Index) {
        if self.version(state).is_ok_and(|now| now == index.version) {
            let mut slot = self.index.lock().unwrap();
            // Keep an already-complete index published by a concurrent search for the same version.
            let replace = match slot.as_ref() {
                Some(existing) if existing.version == index.version && existing.complete => false,
                Some(existing) if existing.version == index.version => {
                    index.complete || index.pages.len() >= existing.pages.len()
                }
                _ => true,
            };
            if replace {
                *slot = Some(Arc::new(index));
            }
        }
    }
    #[cfg(test)]
    fn first_page(&self) -> Option<*const Signature> {
        let index = self.index.lock().unwrap();
        Some(index.as_ref()?.pages.first()?.as_ptr())
    }

    fn describe(&self, path: PathBuf) -> Option<(u64, Vec<u8>)> {
        let meta = path.metadata().ok()?;
        let Ok(modified) = meta.modified() else {
            return describe_thumbnail(&path);
        };
        let len = meta.len();
        let tick = self.preview_tick.fetch_add(1, Ordering::Relaxed);
        if let Some(hit) = self.previews.lock().unwrap().get_mut(&path)
            && (hit.modified, hit.len) == (modified, len)
        {
            hit.last_used = tick;
            return Some(hit.descriptor.clone());
        }
        // Keep the expensive read outside the mutex so the private pool can decode in parallel.
        let descriptor = describe_thumbnail(&path)?;
        let mut cache = self.previews.lock().unwrap();
        if cache.len() >= MAX_THUMBNAILS {
            // Evict the oldest 25% of entries instead of wiping the whole preview cache.
            let mut ages: Vec<u64> = cache.values().map(|p| p.last_used).collect();
            let evict_idx = ages.len() / 4;
            if evict_idx < ages.len() {
                let (_, cutoff, _) = ages.select_nth_unstable(evict_idx);
                let cutoff = *cutoff;
                cache.retain(|_, p| p.last_used > cutoff);
            }
        }
        cache.insert(
            path,
            Preview {
                modified,
                len,
                descriptor: descriptor.clone(),
                last_used: tick,
            },
        );
        Some(descriptor)
    }
}

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
fn timeout() -> ApiError {
    ApiError::new(
        StatusCode::REQUEST_TIMEOUT,
        "Image search cancelled or timed out",
    )
}

#[derive(serde::Deserialize)]
pub struct Request {
    id: String,
    #[serde(default)]
    limit: Option<usize>,
}

pub async fn similar(State(state): State<DaemonState>, Json(body): Json<Request>) -> Response {
    let Ok(permit) = state.image_search.clone().try_acquire_owned() else {
        return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Image search is busy")
            .into_response();
    };
    let result_limit = body.limit.unwrap_or(RESULT_COUNT).clamp(1, RESULT_COUNT);
    let cancel = CancelOnDrop(Arc::default());
    let flag = cancel.0.clone();
    let start = Instant::now();
    // The worker owns the permit until it really stops, even if the socket disappears.
    let work = api::run_json(move || {
        let _permit = permit;
        search(&state, &body.id, result_limit, &|| {
            flag.load(Ordering::Relaxed) || start.elapsed() >= TIME_LIMIT
        })
    });
    tokio::time::timeout(TIME_LIMIT, work)
        .await
        .unwrap_or_else(|_| timeout().into_response())
}

fn thumbnail_for_media(
    state: &DaemonState,
    item: &ItemMedia,
    library_root: Option<&str>,
) -> Option<PathBuf> {
    api::item_dirs(state, &item.eagle_id, library_root)
        .ok()?
        .into_iter()
        .find_map(|dir| {
            let path = api::find_thumbnail_file(&dir, item).ok()?;
            let path = path.canonicalize().ok()?;
            path.starts_with(dir).then_some(path)
        })
}

fn resolve_source(state: &DaemonState, raw: &str) -> Result<(Item, Option<String>), ApiError> {
    let session_id = api::current_session_id();
    let db = read_db(state)?;
    let _view = api::snapshot(&db)?;
    let source = api::resolve_item(&db, raw)?
        .filter(|i| i.trashed_at_ms.is_none())
        .ok_or_else(|| ApiError::not_found("Item not found"))?;
    api::ensure_item_unlocked(state, &db, session_id, source.id)?;
    let library_root = api::read_library_root(&db)?;
    Ok((source, library_root))
}

fn locked_item_ids(state: &DaemonState) -> Result<std::collections::HashSet<u32>, ApiError> {
    let session_id = api::current_session_id();
    let db = read_db(state)?;
    let locked_folders = state
        .locked_folder_ids_for(&db, session_id)
        .map_err(api::storage)?;
    if locked_folders.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let mut out = std::collections::HashSet::new();
    for chunk in locked_folders.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT item_id FROM item_folders WHERE folder_id IN ({placeholders})");
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare locked similarity items"))?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(chunk.iter().map(|fid| i64::from(fid.0))),
                |r| r.get::<_, u32>(0),
            )
            .map_err(sql_err("query locked similarity items"))?;
        for row in rows {
            out.insert(row.map_err(sql_err("read locked similarity item"))?);
        }
    }
    Ok(out)
}

fn load_palettes(
    state: &DaemonState,
    candidates: &[u32],
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<PaletteRow>, ApiError> {
    let mut palettes = Vec::<PaletteRow>::new();
    for chunk in candidates.chunks(500) {
        if cancel() {
            return Err(timeout());
        }
        let db = read_db(state)?;
        let sql = format!(
            "SELECT item_id,r,g,b,ratio FROM item_palettes WHERE item_id IN ({}) ORDER BY item_id,rank",
            vec!["?"; chunk.len()].join(",")
        );
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare swatches"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk), |r| {
                let ratio: f64 = r.get(4)?;
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    if ratio > 1.0 {
                        (ratio / 100.0) as f32
                    } else {
                        ratio as f32
                    },
                ))
            })
            .map_err(sql_err("load swatches"))?;
        for row in rows {
            palettes.push(row.map_err(sql_err("read swatch"))?);
        }
    }
    Ok(palettes)
}

fn load_refine_media(
    state: &DaemonState,
    shortlist: &[(u32, f32)],
) -> Result<(Option<String>, HashMap<u32, ItemMedia>), ApiError> {
    if shortlist.is_empty() {
        return Ok((None, HashMap::new()));
    }
    let db = read_db(state)?;
    let library_root = api::read_library_root(&db)?;
    let mut media = HashMap::with_capacity(shortlist.len());
    for chunk in shortlist.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let sql =
            format!("SELECT id, eagle_id, name, ext, kind FROM items WHERE id IN ({placeholders})");
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare refine media"))?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(chunk.iter().map(|(id, _)| i64::from(*id))),
                |r| {
                    let id: u32 = r.get(0)?;
                    let kind_str: String = r.get(4)?;
                    Ok(ItemMedia {
                        id: ItemId(id),
                        eagle_id: r.get(1)?,
                        name: r.get(2)?,
                        ext: r.get(3)?,
                        kind: MediaKind::from_str_or_other(&kind_str),
                    })
                },
            )
            .map_err(sql_err("load refine media"))?;
        for row in rows {
            let item = row.map_err(sql_err("read refine media"))?;
            media.insert(item.id.0, item);
        }
    }
    Ok((library_root, media))
}

fn hydrate_records(state: &DaemonState, ranked: &[u32]) -> Result<Vec<api::ItemRecord>, ApiError> {
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    let db = read_db(state)?;
    let _view = api::snapshot(&db)?;
    api::load_records(&db, ranked)
}

fn search(
    state: &DaemonState,
    raw: &str,
    result_limit: usize,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<Value, ApiError> {
    if cancel() {
        return Err(timeout());
    }
    let (source, source_root) = resolve_source(state, raw)?;
    let source_media = ItemMedia::from(&source);
    let query = thumbnail_for_media(state, &source_media, source_root.as_deref())
        .and_then(|p| read_preview(&p))
        .or_else(|| {
            if cancel() {
                return None;
            }
            if phoenix_media::heif::is_heif_or_avif_ext(&source.ext) {
                let path = crate::original::source_path(state, raw).ok()?;
                return phoenix_media::heif::decode_heif_or_avif_file(&path);
            }
            if phoenix_media::raw::is_raw_ext(&source.ext) {
                let path = crate::original::source_path(state, raw).ok()?;
                return phoenix_media::raw::decode_raw_file(&path, 512);
            }
            None
        })
        .and_then(|img| Descriptor::from_image(&img))
        .ok_or_else(|| ApiError::bad_request("No readable preview"))?;
    let start = Instant::now();
    let candidates = candidates(state, &query, source.id.0, cancel)?;
    let shortlist_elapsed = start.elapsed();
    let palettes = load_palettes(state, &candidates, cancel)?;
    let swatches = start.elapsed() - shortlist_elapsed;
    let refine_limit = result_limit.saturating_mul(2).clamp(48, REFINE_COUNT);
    let shortlist = shortlist_by_palette_limit(&query, &candidates, palettes, refine_limit, cancel)
        .ok_or_else(timeout)?;
    let (refine_root, media_by_id) = load_refine_media(state, &shortlist)?;
    let ranked = refine_by_structure_limit(
        &query,
        &shortlist,
        result_limit,
        |id| {
            let media = media_by_id.get(&id)?;
            let path = thumbnail_for_media(state, media, refine_root.as_deref())?;
            state.similarity_cache.describe(path)
        },
        cancel,
    )
    .ok_or_else(timeout)?;
    let records = hydrate_records(state, &ranked)?;
    tracing::debug!(
        shortlist = ?shortlist_elapsed,
        ?swatches,
        total = ?start.elapsed(),
        "image search stages"
    );
    Ok(json!(
        records
            .iter()
            .filter(|r| r.trashed.is_none())
            .map(api::item_json)
            .collect::<Vec<_>>()
    ))
}

const CANDIDATE_SQL: &str = "SELECT i.id,i.width,i.height,p.oklab_bin,p.exact_bin,p.r,p.g,p.b
     FROM items i NOT INDEXED LEFT JOIN item_palettes p ON i.id=p.item_id AND
     (p.rank=0 OR (p.ratio<=1 AND p.ratio>=0.1) OR p.ratio>=10)
     WHERE i.id>?1 AND i.trashed_at_ms IS NULL ORDER BY i.id";

// Match FastCatalog's dominant/significant swatches (including legacy placeholder bins)
// and scaled dimensions. Read one bounded page, then retain the best 12k across all pages.
fn candidates(
    state: &DaemonState,
    query: &Descriptor,
    exclude: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<u32>, ApiError> {
    let q = CandidateQuery::new(query);
    if q.loose == 0 {
        return Ok(vec![]);
    }
    let hidden = locked_item_ids(state)?;
    let mut scored = Vec::new();
    let cache = &state.similarity_cache;
    let version = cache.version(state)?;
    // Fast path: if a complete index for `version` is cached, share it via Arc so concurrent
    // searches never block each other or rebuild the index.
    let shared_complete = {
        let guard = cache.index.lock().unwrap();
        guard
            .as_ref()
            .filter(|idx| idx.version == version && idx.complete)
            .cloned()
    };
    if let Some(index) = shared_complete {
        for page in &index.pages {
            if cancel() {
                return Err(timeout());
            }
            q.score_page(
                &mut scored,
                page.iter()
                    .filter(|s| s.id != exclude && !hidden.contains(&s.id))
                    .map(|s| (s.id, s.mask, s.dims)),
            );
        }
        return Ok(scored.into_iter().map(|(_, id)| id).collect());
    }
    let mut index = {
        let mut guard = cache.index.lock().unwrap();
        match guard.take() {
            Some(arc) if arc.version == version => Arc::try_unwrap(arc).unwrap_or_else(|_| Index {
                version,
                ..Default::default()
            }),
            _ => Index {
                version,
                ..Default::default()
            },
        }
    };
    let outcome = scan(state, &q, exclude, &hidden, cancel, &mut index, &mut scored);
    cache.keep(state, index);
    outcome?;
    Ok(scored.into_iter().map(|(_, id)| id).collect())
}

fn scan(
    state: &DaemonState,
    q: &CandidateQuery,
    exclude: u32,
    hidden: &std::collections::HashSet<u32>,
    cancel: &dyn Fn() -> bool,
    index: &mut Index,
    scored: &mut Vec<(f32, u32)>,
) -> Result<(), ApiError> {
    let score_page = |scored: &mut Vec<_>, page: &[Signature]| {
        q.score_page(
            scored,
            page.iter()
                .filter(|s| s.id != exclude && !hidden.contains(&s.id))
                .map(|s| (s.id, s.mask, s.dims)),
        );
    };
    for page in &index.pages {
        if cancel() {
            return Err(timeout());
        }
        score_page(scored, page);
    }
    let mut cursor = index
        .pages
        .last()
        .and_then(|p| p.last())
        .map_or(-1, |s| i64::from(s.id));
    let mut overflow = false;
    while !index.complete {
        if cancel() {
            return Err(timeout());
        }
        let page = {
            let db = read_db(state)?;
            // Keep the rowid range scan. SQLite otherwise chooses an active-extension
            // index and sorts the whole remaining library into a temp tree on every page.
            let mut stmt = db
                .conn()
                .prepare_cached(CANDIDATE_SQL)
                .map_err(sql_err("prepare image search"))?;
            let mut rows = stmt.query([cursor]).map_err(sql_err("query palettes"))?;
            let mut page = Vec::<Signature>::with_capacity(PAGE_SIZE);
            while let Some(r) = rows.next().map_err(sql_err("step palettes"))? {
                let id: u32 = r.get(0).map_err(sql_err("item id"))?;
                if i64::from(id) != cursor {
                    // Read whole items, never split a palette between pages.
                    if page.len() == PAGE_SIZE {
                        break;
                    }
                    cursor = i64::from(id);
                    let w: u32 = r.get(1).unwrap_or(0);
                    let h: u32 = r.get(2).unwrap_or(0);
                    let factor = f64::from(u16::MAX) / f64::from(w.max(h).max(u16::MAX.into()));
                    let scale =
                        |v: u32| ((f64::from(v) * factor).round() as u16).max(u16::from(v > 0));
                    page.push(Signature {
                        id,
                        dims: (scale(w), scale(h)),
                        mask: 0,
                    });
                }
                if let Ok(bin) = r.get::<_, u8>(3) {
                    let exact = r.get::<_, u8>(4).unwrap_or_else(|_| {
                        let (r, g, b) = (
                            r.get(5).unwrap_or(0),
                            r.get(6).unwrap_or(0),
                            r.get(7).unwrap_or(0),
                        );
                        if (r, g, b) == (0, 0, 0) && bin != 0 {
                            bin
                        } else {
                            phoenix_media::palette::srgb_to_oklab_bin(r, g, b)
                        }
                    });
                    for b in [bin, exact] {
                        if b < 128 {
                            page.last_mut().unwrap().mask |= 1u128 << b;
                        }
                    }
                }
            }
            page
        };
        if page.is_empty() {
            index.complete = !overflow;
            break;
        }
        score_page(scored, &page);
        if index.pages.len() < MAX_PAGES {
            index.pages.push(page);
        } else {
            overflow = true;
        }
    }
    if cancel() {
        return Err(timeout());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidate_page_seeks_by_item_id_without_resorting_the_library() {
        let state = DaemonState::open_in_memory().unwrap();
        let db = lock_db(&state).unwrap();
        let mut stmt = db
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {CANDIDATE_SQL}"))
            .unwrap();
        let plan = stmt
            .query_map([4000], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(
            plan.contains("INTEGER PRIMARY KEY") && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );
    }

    #[test]
    fn pages_preserve_every_swatch_and_poll_for_cancellation() {
        let state = DaemonState::open_in_memory().unwrap();
        let source = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            32,
            32,
            image::Rgb([230, 30, 35]),
        ));
        let query = Descriptor::from_image(&source).unwrap();
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch(
                "WITH RECURSIVE ids(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM ids WHERE n<4097)
             INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms)
             SELECT n, 'test'||n,'test','png','image',1,1 FROM ids;
             INSERT INTO item_palettes(item_id,rank,r,g,b,ratio,oklab_bin)
             VALUES (4095,0,10,20,240,0.8,0), (4095,1,230,30,35,0.2,0),
                    (4096,0,230,30,35,90,0), (4097,0,230,30,35,1,0);",
            )
            .unwrap();
        let calls = std::cell::Cell::new(0);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() == 2
        };
        assert_eq!(
            candidates(&state, &query, 4097, &cancel)
                .unwrap_err()
                .status,
            StatusCode::REQUEST_TIMEOUT
        );
        assert_eq!(
            candidates(&state, &query, 4097, &|| false).unwrap(),
            [4095, 4096]
        );
    }

    #[test]
    fn warm_index_rescores_for_each_query_and_invalidates_for_both_writers() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("library.sqlite");
        let state = DaemonState::open_lazy(&path).unwrap();
        let external = rusqlite::Connection::open(&path).unwrap();
        external
            .execute_batch(
                "INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms)
             VALUES (1,'red','Red','png','image',1,1), (2,'blue','Blue','png','image',1,1);
             INSERT INTO item_palettes(item_id,rank,r,g,b,ratio,oklab_bin)
             VALUES (1,0,230,30,35,1,0),(2,0,20,40,240,1,0)",
            )
            .unwrap();
        let query = |color| {
            Descriptor::from_image(&image::DynamicImage::ImageRgb8(
                image::RgbImage::from_pixel(32, 32, image::Rgb(color)),
            ))
            .unwrap()
        };
        let red = query([230, 30, 35]);
        let blue = query([20, 40, 240]);
        let find = |q| candidates(&state, q, 0, &|| false).unwrap();
        assert_eq!(find(&red), [1]);
        let page = || {
            state
                .similarity_cache
                .index
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .pages[0]
                .as_ptr()
        };
        let original = page();
        assert_eq!(find(&blue), [2]);
        assert_eq!(original, page());
        assert!(candidates(&state, &red, 1, &|| false).unwrap().is_empty());
        assert_eq!(
            candidates(&state, &red, 0, &|| true).unwrap_err().status,
            StatusCode::REQUEST_TIMEOUT
        );
        assert_eq!(original, page());
        external
            .execute("UPDATE items SET trashed_at_ms=123 WHERE id=1", [])
            .unwrap();
        assert!(find(&red).is_empty());
        lock_db(&state)
            .unwrap()
            .conn()
            .execute(
                "UPDATE item_palettes SET r=230,g=30,b=35 WHERE item_id=2",
                [],
            )
            .unwrap();
        assert_eq!(find(&red), [2]);
        assert!(find(&blue).is_empty());
    }

    #[test]
    fn thumbnail_signatures_are_refreshed_when_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.png");
        let cache = Cache::default();
        let paint = |width, rgb| {
            image::RgbImage::from_pixel(width, 64, image::Rgb(rgb))
                .save(&path)
                .unwrap()
        };
        paint(64, [200, 10, 10]);
        let red = cache.describe(path.clone()).unwrap();
        assert_eq!(cache.describe(path.clone()).unwrap(), red);
        paint(256, [10, 10, 210]);
        assert_ne!(cache.describe(path.clone()).unwrap().1, red.1);
        std::fs::remove_file(&path).unwrap();
        assert!(cache.describe(path).is_none());
    }

    #[test]
    fn dropping_the_request_stops_the_worker() {
        let guard = CancelOnDrop(Arc::default());
        let flag = guard.0.clone();
        drop(guard);
        let state = DaemonState::open_in_memory().unwrap();
        assert_eq!(
            search(&state, "x", RESULT_COUNT, &|| flag.load(Ordering::Relaxed))
                .unwrap_err()
                .status,
            StatusCode::REQUEST_TIMEOUT
        );
    }

    fn colour(rgb: [u8; 3]) -> Descriptor {
        Descriptor::from_image(&image::DynamicImage::ImageRgb8(
            image::RgbImage::from_pixel(32, 32, image::Rgb(rgb)),
        ))
        .unwrap()
    }

    const RED_ITEMS: &str =
        "INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms)
         VALUES (1,'a','A','png','image',1,1), (2,'b','B','png','image',1,1);
         INSERT INTO item_palettes(item_id,rank,r,g,b,ratio,oklab_bin)
         VALUES (1,0,230,30,35,1,0), (2,0,230,30,35,1,0)";

    #[test]
    fn a_cancelled_cold_build_keeps_its_pages_and_the_next_search_continues() {
        let state = DaemonState::open_in_memory().unwrap();
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch(
                "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<4100)
                 INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms)
                 SELECT n,'t'||n,'t','png','image',1,1 FROM ids;
                 INSERT INTO item_palettes(item_id,rank,r,g,b,ratio,oklab_bin)
                 SELECT n,0,230,30,35,1,0 FROM (SELECT id AS n FROM items);",
            )
            .unwrap();
        let red = colour([230, 30, 35]);
        let calls = std::cell::Cell::new(0);
        // The first page is read, then the request is cancelled (a 25 s timeout looks the same).
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() >= 2
        };
        assert_eq!(
            candidates(&state, &red, 0, &cancel).unwrap_err().status,
            StatusCode::REQUEST_TIMEOUT
        );
        let cache = &state.similarity_cache;
        let first = cache.first_page().expect("the partial index is kept");
        {
            let index = cache.index.lock().unwrap();
            let index = index.as_ref().unwrap();
            assert_eq!((index.pages.len(), index.complete), (1, false));
        }
        // The next search scores the kept page and reads only the rest.
        let all = candidates(&state, &red, 0, &|| false).unwrap();
        assert_eq!(all.len(), 4100);
        assert_eq!(cache.first_page(), Some(first));
        let index = cache.index.lock().unwrap();
        let index = index.as_ref().unwrap();
        assert_eq!((index.pages.len(), index.complete), (2, true));
    }

    #[test]
    fn commits_that_leave_the_active_set_alone_keep_the_index() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("library.sqlite");
        let state = DaemonState::open_lazy(&path).unwrap();
        let external = rusqlite::Connection::open(&path).unwrap();
        external.execute_batch(RED_ITEMS).unwrap();
        let red = colour([230, 30, 35]);
        let find = || candidates(&state, &red, 0, &|| false).unwrap();
        assert_eq!(find(), [1, 2]);
        let page = state.similarity_cache.first_page().unwrap();
        // What the desktop does all day: palette-key backfill, seen marks, ratings, settings.
        let exact = phoenix_media::palette::srgb_to_oklab_bin(230, 30, 35);
        external
            .execute_batch(&format!(
                "UPDATE item_palettes SET exact_bin={exact}, hue_bucket=1;
                 UPDATE items SET seen=1, rating=3, favourite=1, modified_at_ms=99 WHERE id=1;
                 INSERT OR REPLACE INTO schema_meta(key,value) VALUES('theme','dark');"
            ))
            .unwrap();
        assert_eq!(find(), [1, 2]);
        assert_eq!(state.similarity_cache.first_page(), Some(page), "kept");
        // A new item, or one leaving the active set, rebuilds it.
        external
            .execute_batch(
                "INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms)
                 VALUES (3,'c','C','png','image',1,1);
                 INSERT INTO item_palettes(item_id,rank,r,g,b,ratio,oklab_bin)
                 VALUES (3,0,230,30,35,1,0);",
            )
            .unwrap();
        assert_eq!(find(), [1, 2, 3]);
        external
            .execute("UPDATE items SET trashed_at_ms=5 WHERE id=2", [])
            .unwrap();
        assert_eq!(find(), [1, 3]);
        external
            .execute("UPDATE items SET trashed_at_ms=NULL WHERE id=2", [])
            .unwrap();
        external
            .execute("UPDATE items SET trashed_at_ms=5 WHERE id=3", [])
            .unwrap();
        assert_eq!(
            find(),
            [1, 2],
            "trash one and restore another between searches"
        );
    }

    #[test]
    fn batch_edits_invalidate_only_when_they_change_the_active_set() {
        let state = DaemonState::open_in_memory().unwrap();
        lock_db(&state)
            .unwrap()
            .conn()
            .execute_batch(RED_ITEMS)
            .unwrap();
        let red = colour([230, 30, 35]);
        let find = || candidates(&state, &red, 0, &|| false).unwrap();
        assert_eq!(find(), [1, 2]);
        let page = state.similarity_cache.first_page().unwrap();
        for action in ["seen", "favorite", "rate"] {
            crate::api::edit_matching(
                &state,
                &json!({"scope":"all","action":action,"stars":3,"expected":2}),
            )
            .unwrap();
            assert_eq!(find(), [1, 2]);
            assert_eq!(state.similarity_cache.first_page(), Some(page), "{action}");
        }
        crate::api::edit_matching(
            &state,
            &json!({"scope":"all","action":"trash","expected":2}),
        )
        .unwrap();
        assert!(find().is_empty(), "trashing a whole set empties the index");
    }

    fn halves_image(left: [u8; 3], right: [u8; 3]) -> image::RgbImage {
        image::RgbImage::from_fn(64, 64, |x, _| image::Rgb(if x < 32 { left } else { right }))
    }

    fn write_upload_thumb(
        library_dir: &std::path::Path,
        eagle_id: &str,
        name: &str,
        img: &image::RgbImage,
    ) {
        let info = library_dir.join("uploads").join(format!("{eagle_id}.info"));
        std::fs::create_dir_all(&info).unwrap();
        img.save(info.join(format!("{name}.png"))).unwrap();
        img.save(info.join(format!("{name}_thumbnail.png")))
            .unwrap();
    }

    fn insert_item_with_palette(
        conn: &rusqlite::Connection,
        id: u32,
        eagle_id: &str,
        name: &str,
        swatches: &[(u8, u8, u8, f64)],
    ) {
        conn.execute(
            "INSERT INTO items(id,eagle_id,name,ext,kind,width,height,created_at_ms,modified_at_ms)
             VALUES (?1,?2,?3,'png','image',64,64,1,1)",
            rusqlite::params![id, eagle_id, name],
        )
        .unwrap();
        for (rank, &(r, g, b, ratio)) in swatches.iter().enumerate() {
            let bin = i64::from(phoenix_media::palette::srgb_to_oklab_bin(r, g, b));
            conn.execute(
                "INSERT INTO item_palettes(item_id,rank,r,g,b,ratio,oklab_bin,exact_bin)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?7)",
                rusqlite::params![id, rank as i64, r, g, b, ratio, bin],
            )
            .unwrap();
        }
    }

    fn json_ids(value: &Value) -> Vec<String> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn similarity_search_reads_via_wal_pool_while_writer_lock_is_held() {
        let folder = tempfile::tempdir().unwrap();
        let db_path = folder.path().join("library.sqlite");
        let state = DaemonState::open_lazy(&db_path)
            .unwrap()
            .with_library_dir(folder.path());
        assert!(state.reader_count() >= 1, "file-backed WAL reader pool");

        let red = [235, 30, 35];
        let blue = [25, 40, 235];
        let green = [20, 220, 40];
        let same_img = halves_image(red, blue);
        let mirrored_img = halves_image(blue, red);
        let red_blue = [
            (red[0], red[1], red[2], 0.5),
            (blue[0], blue[1], blue[2], 0.5),
        ];
        let green_only = [(green[0], green[1], green[2], 1.0)];

        {
            let db = lock_db(&state).unwrap();
            let conn = db.conn();
            insert_item_with_palette(conn, 1, "src", "Source", &red_blue);
            insert_item_with_palette(conn, 2, "same-layout", "Same", &red_blue);
            insert_item_with_palette(conn, 3, "mirrored", "Mirrored", &red_blue);
            insert_item_with_palette(conn, 4, "no-thumb", "NoThumb", &red_blue);
            insert_item_with_palette(conn, 5, "green", "Green", &green_only);
        }
        write_upload_thumb(folder.path(), "src", "Source", &same_img);
        write_upload_thumb(folder.path(), "same-layout", "Same", &same_img);
        write_upload_thumb(folder.path(), "mirrored", "Mirrored", &mirrored_img);

        let baseline = json_ids(&search(&state, "src", RESULT_COUNT, &|| false).unwrap());
        assert_eq!(
            baseline,
            vec!["same-layout", "mirrored", "no-thumb"],
            "stage-3 thumbnail structure ranks identical layout ahead of mirrored and missing"
        );

        // Reset caches so every stage genuinely queries SQLite and decodes thumbnails on disk.
        *state.similarity_cache.index.lock().unwrap() = None;
        state.similarity_cache.previews.lock().unwrap().clear();
        let version = state.similarity_cache.version(&state).unwrap();

        // Hold BOTH the daemon's writer mutex AND an open SQLite write transaction (`BEGIN
        // IMMEDIATE`) on this thread. Any stage touching `lock_db` would deadlock immediately.
        {
            let writer = lock_db(&state).unwrap();
            writer
                .conn()
                .execute_batch("BEGIN IMMEDIATE; UPDATE items SET seen = 1 WHERE id = 1;")
                .unwrap();

            let (source, root) = resolve_source(&state, "src").unwrap();
            let query = thumbnail_for_media(&state, &ItemMedia::from(&source), root.as_deref())
                .and_then(|p| read_preview(&p))
                .and_then(|img| Descriptor::from_image(&img))
                .unwrap();
            let q = CandidateQuery::new(&query);
            let mut index = Index {
                version,
                ..Default::default()
            };
            let mut scored = Vec::new();
            scan(
                &state,
                &q,
                source.id.0,
                &std::collections::HashSet::new(),
                &|| false,
                &mut index,
                &mut scored,
            )
            .unwrap();
            let cand_ids: Vec<u32> = scored.into_iter().map(|(_, id)| id).collect();
            let palettes = load_palettes(&state, &cand_ids, &|| false).unwrap();
            let shortlist = shortlist_by_palette(&query, &cand_ids, palettes, &|| false).unwrap();
            let (refine_root, media_by_id) = load_refine_media(&state, &shortlist).unwrap();
            let ranked = refine_by_structure(
                &query,
                &shortlist,
                |id| {
                    let media = media_by_id.get(&id)?;
                    let path = thumbnail_for_media(&state, media, refine_root.as_deref())?;
                    state.similarity_cache.describe(path)
                },
                &|| false,
            )
            .unwrap();
            let records = hydrate_records(&state, &ranked).unwrap();
            let under_writer_lock: Vec<String> = records
                .iter()
                .filter(|r| r.trashed.is_none())
                .map(|r| r.eagle_id.clone())
                .collect();
            assert_eq!(under_writer_lock, baseline);

            writer.conn().execute_batch("ROLLBACK;").unwrap();
        }

        // Exercise the full `/api/item/similar` handler while a background writer commits
        // metadata updates under `lock_db`.
        let stop = Arc::new(AtomicBool::new(false));
        let writer_stop = Arc::clone(&stop);
        let writer_state = state.clone();
        let writer_thread = std::thread::spawn(move || {
            let mut toggle = 0i64;
            while !writer_stop.load(Ordering::Relaxed) {
                if let Ok(db) = lock_db(&writer_state) {
                    toggle ^= 1;
                    let _ = db
                        .conn()
                        .execute("UPDATE items SET seen = ?1 WHERE id = 2", [toggle]);
                    writer_state.similarity_cache.metadata_write(1);
                    std::thread::sleep(Duration::from_millis(2));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for _ in 0..3 {
            *state.similarity_cache.index.lock().unwrap() = None;
            let resp = rt.block_on(similar(
                State(state.clone()),
                Json(Request {
                    id: "src".into(),
                    limit: None,
                }),
            ));
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = rt
                .block_on(axum::body::to_bytes(resp.into_body(), usize::MAX))
                .unwrap();
            let payload: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json_ids(&payload["data"]), baseline);
        }

        stop.store(true, Ordering::Relaxed);
        writer_thread.join().unwrap();
    }

    #[test]
    fn stage_three_refinement_executes_o1_queries_for_many_candidates() {
        use std::sync::atomic::AtomicUsize;

        let folder = tempfile::tempdir().unwrap();
        let db_path = folder.path().join("library.sqlite");
        let state = DaemonState::open_lazy(&db_path)
            .unwrap()
            .with_library_dir(folder.path());
        assert!(state.reader_count() >= 1, "file-backed WAL reader pool");

        let red = [235, 30, 35];
        let blue = [25, 40, 235];
        let same_img = halves_image(red, blue);
        let mirrored_img = halves_image(blue, red);
        let red_blue = [
            (red[0], red[1], red[2], 0.5),
            (blue[0], blue[1], blue[2], 0.5),
        ];

        const CANDIDATE_COUNT: u32 = 64;
        const BEST_ID: u32 = 42;
        {
            let db = lock_db(&state).unwrap();
            let conn = db.conn();
            insert_item_with_palette(conn, 1, "src", "Source", &red_blue);
            for id in 2..=(1 + CANDIDATE_COUNT) {
                insert_item_with_palette(
                    conn,
                    id,
                    &format!("cand-{id}"),
                    &format!("Cand{id}"),
                    &red_blue,
                );
            }
        }
        write_upload_thumb(folder.path(), "src", "Source", &same_img);
        for id in 2..=(1 + CANDIDATE_COUNT) {
            let img = if id == BEST_ID {
                &same_img
            } else {
                &mirrored_img
            };
            write_upload_thumb(
                folder.path(),
                &format!("cand-{id}"),
                &format!("Cand{id}"),
                img,
            );
        }

        // Attach a SQLite authorizer to the writer connection and every pooled reader connection
        // to count `SELECT` statements executed on each.
        let writer_selects = Arc::new(AtomicUsize::new(0));
        let reader_selects = Arc::new(AtomicUsize::new(0));
        {
            let mut writer = lock_db(&state).unwrap();
            let wc = Arc::clone(&writer_selects);
            writer
                .conn_mut()
                .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                    if matches!(ctx.action, rusqlite::hooks::AuthAction::Select) {
                        wc.fetch_add(1, Ordering::SeqCst);
                    }
                    rusqlite::hooks::Authorization::Allow
                }))
                .unwrap();
            // Hold all pooled reader guards simultaneously so every slot is instrumented.
            let mut readers: Vec<_> = (0..state.reader_count())
                .map(|_| read_db(&state).unwrap())
                .collect();
            for reader in &mut readers {
                let rc = Arc::clone(&reader_selects);
                reader
                    .conn_mut()
                    .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                        if matches!(ctx.action, rusqlite::hooks::AuthAction::Select) {
                            rc.fetch_add(1, Ordering::SeqCst);
                        }
                        rusqlite::hooks::Authorization::Allow
                    }))
                    .unwrap();
            }
        }

        let query = Descriptor::from_image(&image::DynamicImage::ImageRgb8(same_img)).unwrap();
        let shortlist: Vec<(u32, f32)> = (2..=(1 + CANDIDATE_COUNT)).map(|id| (id, 0.0)).collect();

        writer_selects.store(0, Ordering::SeqCst);
        reader_selects.store(0, Ordering::SeqCst);
        let (refine_root, media_by_id) = load_refine_media(&state, &shortlist).unwrap();
        let batch_selects = reader_selects.load(Ordering::SeqCst);
        assert!(
            (1..=2).contains(&batch_selects),
            "expected O(1) (<= 2) SQLite queries for {CANDIDATE_COUNT} stage-3 candidates, got {batch_selects}"
        );
        assert_eq!(
            writer_selects.load(Ordering::SeqCst),
            0,
            "stage-3 media prefetch must never query on the writer connection"
        );

        let ranked = refine_by_structure(
            &query,
            &shortlist,
            |id| {
                let media = media_by_id.get(&id)?;
                let path = thumbnail_for_media(&state, media, refine_root.as_deref())?;
                state.similarity_cache.describe(path)
            },
            &|| false,
        )
        .unwrap();
        assert_eq!(
            reader_selects.load(Ordering::SeqCst),
            batch_selects,
            "parallel stage-3 thumbnail decode must execute zero SQLite queries"
        );
        assert_eq!(writer_selects.load(Ordering::SeqCst), 0);
        assert_eq!(ranked.len(), CANDIDATE_COUNT as usize);
        assert_eq!(
            ranked[0], BEST_ID,
            "decoded thumbnails must rank the matching layout first"
        );

        // Full end-to-end search must execute zero `SELECT` statements on the writer connection.
        writer_selects.store(0, Ordering::SeqCst);
        reader_selects.store(0, Ordering::SeqCst);
        let ids = json_ids(&search(&state, "src", RESULT_COUNT, &|| false).unwrap());
        assert_eq!(ids.len(), CANDIDATE_COUNT as usize);
        assert_eq!(ids[0], format!("cand-{BEST_ID}"));
        assert_eq!(
            writer_selects.load(Ordering::SeqCst),
            0,
            "end-to-end similarity search must run all SELECTs on the WAL reader pool"
        );

        // Local benign metadata writes keep `data_version` stable, so `Cache::version` must
        // serve `palette_rows` from `palette_memo` (only the 2-SELECT Token query on `read_db`,
        // never recounting `item_palettes`).
        crate::api::edit_matching(
            &state,
            &json!({"scope":"all","action":"seen","expected":1 + CANDIDATE_COUNT}),
        )
        .unwrap();
        writer_selects.store(0, Ordering::SeqCst);
        reader_selects.store(0, Ordering::SeqCst);
        let _ = state.similarity_cache.version(&state).unwrap();
        assert_eq!(writer_selects.load(Ordering::SeqCst), 0);
        // Token query has 1 outer SELECT + 1 scalar subquery `SELECT coalesce(max(id),0) FROM items`
        // = 2 SELECT authorizer callbacks; an unmemoised `SELECT count(*) FROM item_palettes` would add a 3rd.
        assert_eq!(
            reader_selects.load(Ordering::SeqCst),
            2,
            "benign local writes must not recount item_palettes"
        );
    }
}
