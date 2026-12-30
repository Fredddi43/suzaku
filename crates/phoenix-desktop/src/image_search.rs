//! Image search: pick a file, drop one on the popover, paste one from the clipboard (or start
//! from a library item) and show the library items that look most like it, best match first.
//!
//! What "looks like" means here: when `"Find similar"` starts from a library item that has an
//! on-device SigLIP2 embedding stored in `InMemoryEmbeddingIndex`, it ranks conceptually similar
//! (active, unlocked) items by cosine similarity first. When searching from an external file,
//! clipboard paste, or an item without a stored SigLIP2 embedding yet, it falls back seamlessly
//! to a three-stage visual pipeline built from what every item has (palette bins, OKLab palette
//! distance, and thumbnail perceptual hash + 8 × 8 mean-colour grid):
//!
//! 1. **Candidates** (in RAM): every item whose stored palette shares one of the query's
//!    dominant colour bins is scored by how close its bins sit to each query colour (an exact
//!    bin beats a neighbour beats a loose match; the aspect ratio breaks ties), and the best
//!    12,000 go on. Nothing is sampled: an exact duplicate scores best and cannot be
//!    thinned away, however large the library.
//! 2. **Palette distance** (one batched SQLite read): how far each candidate's swatches sit from
//!    the query's, in OKLab, weighted by area, both ways.
//! 3. **Structure** (the best 480 only): the candidate's cached thumbnail is decoded
//!    and compared by perceptual hash (`phoenix_media::hash`) and an 8 × 8 mean-colour grid.
//!
//! Everything runs on a worker thread (decodes on a small private pool, so catalog queries keep
//! the global one), is cancelled the moment a newer search starts or the results are cleared,
//! and the UI thread only applies the finished id list as a
//! `SimilarSet` in the live query (`ExtraQuery::similar`), so it combines with the other
//! filters and honours the grid's usual virtualisation.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use image::DynamicImage;

use crate::filters::SimilarSet;
use crate::library::LiveLibrary;
use crate::state::DesktopState;
use phoenix_core::ItemId;
use phoenix_media::similarity::CANDIDATE_CAP;
use phoenix_media::similarity::{
    CandidateQuery, Descriptor, describe_thumbnail, read_preview, refine_by_structure,
    shortlist_by_palette,
};

/// Where the query image comes from.
#[derive(Debug, Clone)]
pub enum ImageSource {
    File(PathBuf),
    /// PNG bytes from the clipboard.
    Png(Arc<[u8]>),
    /// A library item (its own thumbnail is the query).
    Item(ItemId),
}

/// Stage 1: the best 12,000 catalog items by a cheap in-RAM distance to the query.
/// The catalog lock is held only to copy bitmaps and the pool's few columns; the scoring itself
/// runs after it is released. `None` when the search was cancelled or the catalog is not ready.
fn cheap_candidates(
    lib: &LiveLibrary,
    query: &Descriptor,
    exclude: Option<u32>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<u32>> {
    let q = CandidateQuery::new(query);
    let (bins, pool) = lib.with_fresh_catalog(|cat| {
        let mut any = roaring::RoaringBitmap::new();
        let mut bins = Vec::new();
        for (&bin, found) in &cat.by_oklab_bin {
            if bin < 128 && q.loose & (1u128 << bin) != 0 {
                any |= found;
                bins.push((1u128 << bin, found.clone()));
            }
        }
        any &= &cat.active;
        if let Some(slot) = exclude.and_then(|id| cat.slot_of(id)) {
            any.remove(slot);
        }
        let pool = any
            .iter()
            .map(|slot| (slot, cat.ids[slot as usize], cat.dims[slot as usize]))
            .collect::<Vec<_>>();
        (bins, pool)
    })?;
    // Iterate only the matching bits. Probing every bin per candidate would be
    // expensive on a million-item library with a broad query palette.
    let mut masks = vec![0u128; pool.last().map_or(0, |&(slot, _, _)| slot as usize + 1)];
    for (bit, slots) in bins {
        if cancelled() {
            return None;
        }
        for slot in slots {
            if let Some(mask) = masks.get_mut(slot as usize) {
                *mask |= bit;
            }
        }
    }
    let mut scored = Vec::with_capacity(pool.len().min(2 * CANDIDATE_CAP));
    for chunk in pool.chunks(CANDIDATE_CAP) {
        if cancelled() {
            return None;
        }
        q.score_page(
            &mut scored,
            chunk
                .iter()
                .map(|&(slot, id, dims)| (id, masks[slot as usize], dims)),
        );
    }
    Some(scored.into_iter().map(|(_, id)| id).collect())
}

/// Ranks the library against `query`: best match first, at most 240 ids.
/// `exclude` (the source item of "find similar") never appears in its own results. `None` when
/// `cancelled` turned true part-way (checked between stages and per decoded thumbnail).
pub fn rank_library(
    lib: &LiveLibrary,
    query: &Descriptor,
    exclude: Option<u32>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Result<Vec<u32>, String>> {
    // 1. Candidates by a cheap colour-bin distance over the whole pool (in RAM).
    let Some(candidates) = cheap_candidates(lib, query, exclude, cancelled) else {
        // `None` is either a cancel or a catalog that went stale under us (an edit or a
        // rebuild in flight). Neither is "no similar items": the second one says so.
        return if cancelled() {
            None
        } else {
            Some(Err(INDEX_BUSY.to_string()))
        };
    };
    if candidates.is_empty() || cancelled() {
        return if cancelled() {
            None
        } else {
            Some(Ok(Vec::new()))
        };
    }

    let shortlist = shortlist_by_palette(
        query,
        &candidates,
        lib.item_palette_rows(&candidates),
        cancelled,
    )?;
    if cancelled() {
        return None;
    }
    let refine_ids: Vec<u32> = shortlist.iter().map(|(id, _)| *id).collect();
    let thumb_hints = lib.item_thumb_hints(&refine_ids);
    refine_by_structure(
        query,
        &shortlist,
        |id| {
            let hint = thumb_hints.get(&id)?;
            describe_thumbnail(&lib.resolve_thumb_from_hint(hint)?)
        },
        cancelled,
    )
    .map(Ok)
}

/// What a search reports when the in-memory index is loading or being rebuilt after an edit.
const INDEX_BUSY: &str = "The library index is busy (loading or updating). Try again in a moment";

/// A finished search, waiting for the UI thread.
struct Finished {
    token: u64,
    label: String,
    result: Result<Vec<u32>, String>,
}

static INBOX: OnceLock<Mutex<Vec<Finished>>> = OnceLock::new();
/// Source of unique search tokens.
static TOKEN: AtomicU64 = AtomicU64::new(1);

fn next_token() -> u64 {
    TOKEN.fetch_add(1, Ordering::SeqCst) + 1
}

fn decode_source(
    lib: &LiveLibrary,
    source: &ImageSource,
) -> Result<(DynamicImage, Option<u32>), String> {
    match source {
        ImageSource::File(path) => image::ImageReader::open(path)
            .map_err(|e| format!("Could not open {}: {e}", path.display()))?
            .with_guessed_format()
            .map_err(|e| e.to_string())?
            .decode()
            .map(|img| (img, None))
            .map_err(|_| "That file is not an image Suzaku can read".to_string()),
        ImageSource::Png(bytes) => image::load_from_memory(bytes)
            .map(|img| (img, None))
            .map_err(|_| "The clipboard image could not be read".to_string()),
        ImageSource::Item(id) => {
            let path = lib
                .resolve_thumb_for_item(*id)
                .or_else(|| lib.resolve_original_for_item(*id))
                .ok_or_else(|| "That item has no preview to compare".to_string())?;
            read_preview(&path)
                .map(|img| (img, Some(id.0)))
                .ok_or_else(|| "That item has no preview to compare".to_string())
        }
    }
}

/// The search outcome; `None` when it was cancelled before it finished.
fn run_search_cancellable(
    lib: &LiveLibrary,
    source: &ImageSource,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Result<Vec<u32>, String>> {
    // When "Find similar" is triggered on a library item that already has a stored SigLIP2
    // embedding, rank conceptually similar images by cosine similarity (excluding trashed and
    // locked-folder items). Otherwise fall back seamlessly to palette / pHash / 8x8 color-grid.
    if let ImageSource::Item(item_id) = source {
        if cancelled() {
            return None;
        }
        match lib.find_similar_by_siglip2(*item_id, 240) {
            Ok(crate::siglip2::backfill::SemanticSimilarOutcome::Matches(ids)) => {
                return (!cancelled()).then_some(Ok(ids));
            }
            Ok(crate::siglip2::backfill::SemanticSimilarOutcome::Blocked) => {
                return (!cancelled()).then_some(Ok(Vec::new()));
            }
            Ok(crate::siglip2::backfill::SemanticSimilarOutcome::NoEmbedding) | Err(_) => {}
        }
    }
    let prepared = decode_source(lib, source).and_then(|(img, exclude)| {
        Descriptor::from_image(&img)
            .map(|desc| (desc, exclude))
            .ok_or_else(|| "The image is empty".to_string())
    });
    if cancelled() {
        return None;
    }
    let (desc, exclude) = match prepared {
        Ok(ok) => ok,
        Err(message) => return Some(Err(message)),
    };
    if !lib.is_catalog_ready() {
        return Some(Err(INDEX_BUSY.to_string()));
    }
    rank_library(lib, &desc, exclude, cancelled)
}

#[cfg(test)]
fn run_search(lib: &LiveLibrary, source: &ImageSource) -> Result<Vec<u32>, String> {
    run_search_cancellable(lib, source, &|| false).unwrap_or_else(|| Err("cancelled".into()))
}

fn source_label(source: &ImageSource) -> String {
    match source {
        ImageSource::File(p) => p
            .file_name()
            .map_or_else(|| "image".to_string(), |n| n.to_string_lossy().into_owned()),
        ImageSource::Png(_) => "pasted image".to_string(),
        ImageSource::Item(id) => format!("item {}", id.0),
    }
}

impl DesktopState {
    /// Starts an image search; the ranking runs on a worker thread and lands through
    /// [`Self::drain_image_search`]. Without a window waker (tests, snapshots) it runs inline.
    pub fn start_image_search(&mut self, source: ImageSource) {
        let Some(lib) = self.live_library.clone() else {
            self.filter_ui.image_note =
                Some("Open a Suzaku library to search by image".to_string());
            return;
        };
        // A new search supersedes the one still running: bumping the shared generation is what
        // the old worker checks between its stages and per decoded thumbnail.
        let token = next_token();
        self.filter_ui
            .image_generation
            .store(token, Ordering::SeqCst);
        self.filter_ui.image_busy = true;
        self.filter_ui.image_note = None;
        self.image_search_token = token;
        let generation = Arc::clone(&self.filter_ui.image_generation);
        let label = match &source {
            ImageSource::Item(id) => self
                .store
                .index_of(*id)
                .and_then(|index| self.store.get(index))
                .map_or_else(|| source_label(&source), |item| item.name.clone()),
            other => source_label(other),
        };
        let inbox = INBOX.get_or_init(|| Mutex::new(Vec::new()));
        match self.waker.clone() {
            Some(waker) => {
                std::thread::Builder::new()
                    .name("suzaku-image-search".to_string())
                    .spawn(move || {
                        let cancelled = || generation.load(Ordering::SeqCst) != token;
                        // A cancelled search leaves nothing behind (and wakes nobody).
                        let Some(result) = run_search_cancellable(&lib, &source, &cancelled) else {
                            return;
                        };
                        if cancelled() {
                            return;
                        }
                        if let Ok(mut guard) = inbox.lock() {
                            guard.push(Finished {
                                token,
                                label,
                                result,
                            });
                        }
                        waker();
                    })
                    .ok();
            }
            None => {
                let cancelled = || generation.load(Ordering::SeqCst) != token;
                if let Some(result) = run_search_cancellable(&lib, &source, &cancelled)
                    && let Ok(mut guard) = inbox.lock()
                {
                    guard.push(Finished {
                        token,
                        label,
                        result,
                    });
                }
                self.drain_image_search();
            }
        }
    }

    /// Applies a finished image search on the UI thread (call from the poll hook). Returns
    /// `true` when something changed.
    pub fn drain_image_search(&mut self) -> bool {
        let Some(inbox) = INBOX.get() else {
            return false;
        };
        let finished: Vec<Finished> = {
            let Ok(mut guard) = inbox.lock() else {
                return false;
            };
            if guard.is_empty() {
                return false;
            }
            std::mem::take(&mut *guard)
        };
        let mut changed = false;
        for done in finished {
            // A newer search (or a cancel) superseded this one.
            if done.token != self.image_search_token {
                continue;
            }
            self.filter_ui.image_busy = false;
            changed = true;
            match done.result {
                Ok(ids) if ids.is_empty() => {
                    self.filter_ui.image_note =
                        Some("No similar items found in this library".to_string());
                }
                Ok(ids) => {
                    let count = ids.len();
                    self.extra.similar = Some(SimilarSet {
                        ids: Arc::new(ids),
                        token: done.token,
                        label: done.label,
                    });
                    // Results span the whole library, not the folder that happened to be open;
                    // clearing the search takes the user back to where they were.
                    if self.filter_ui.image_prev_view.is_none() {
                        self.filter_ui.image_prev_view =
                            Some((self.active_view, self.active_folder));
                    }
                    self.cancel_board_crop();
                    self.active_view = crate::state::ActiveView::AllItems;
                    self.active_folder = None;
                    self.filter_popover_open = false;
                    // The ranking found this many; the other filters may show fewer.
                    self.status_toast = Some(format!("Ranked the {count} closest matches"));
                    self.refresh_live_query();
                }
                Err(message) => self.filter_ui.image_note = Some(message),
            }
        }
        changed
    }

    /// Stops a running image search (its worker sees the new generation and gives up) without
    /// touching the result set or the view.
    pub fn cancel_image_search(&mut self) {
        let token = next_token();
        self.filter_ui
            .image_generation
            .store(token, Ordering::SeqCst);
        self.image_search_token = token;
        self.filter_ui.image_busy = false;
    }

    /// Drops the image-search result set and any search still running, and goes back to the
    /// folder or view the results replaced (unless the user already moved somewhere else).
    pub fn clear_image_search(&mut self) {
        self.cancel_image_search();
        let had_results = self.extra.similar.take().is_some();
        if let Some((view, folder)) = self.filter_ui.image_prev_view.take()
            && self.active_view == crate::state::ActiveView::AllItems
            && self.active_folder.is_none()
        {
            self.cancel_board_crop();
            self.active_view = view;
            self.active_folder = folder;
            self.last_query = None;
            self.refresh_live_query();
        } else if had_results {
            self.refresh_live_query();
        }
    }

    /// Whether the grid is showing image-search results.
    pub fn image_search_active(&self) -> bool {
        self.extra.similar.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(r: u8, g: u8, b: u8) -> DynamicImage {
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            64,
            64,
            image::Rgba([r, g, b, 255]),
        ))
    }

    /// A library whose items 3 and 4 are red, item 5 blue and item 1 green (palette rows only:
    /// the fixture has no thumbnails, so ranking falls back to colour distance).
    fn palette_library(tag: &str) -> (Arc<LiveLibrary>, std::path::PathBuf) {
        let (_seed, dir) = crate::library::tests::seeded_library(tag);
        {
            let conn = rusqlite::Connection::open(dir.join("phoenix.db")).expect("db");
            let bin = |r, g, b| i64::from(phoenix_media::palette::srgb_to_oklab_bin(r, g, b));
            for (item, (r, g, b)) in [
                (3, (250, 10, 10)),
                (4, (225, 40, 40)),
                (5, (20, 30, 230)),
                (1, (20, 220, 40)),
            ] {
                conn.execute(
                    "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin) VALUES (?1, 0, ?2, ?3, ?4, 0.9, ?5)",
                    rusqlite::params![item, r, g, b, bin(r as u8, g as u8, b as u8)],
                )
                .expect("palette row");
            }
        }
        let lib = Arc::new(LiveLibrary::open(&dir.join("phoenix.db")).expect("open"));
        crate::library::tests::install_catalog(&lib);
        (lib, dir)
    }

    fn write_png(dir: &std::path::Path, name: &str, rgb: (u8, u8, u8)) -> std::path::PathBuf {
        let path = dir.join(name);
        solid(rgb.0, rgb.1, rgb.2).save(&path).expect("write png");
        path
    }

    #[test]
    fn a_red_query_finds_the_red_items_best_first_and_never_the_others() {
        let (lib, dir) = palette_library("imgsearch-rank");
        let png = write_png(&dir, "query.png", (235, 30, 30));
        let ids = run_search(&lib, &ImageSource::File(png)).expect("search");
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(ids[0], 4, "the nearer red ranks first");
        assert_eq!(ids[1], 3);
        assert!(!ids.contains(&5) && !ids.contains(&1));
        // Clipboard PNG bytes work the same way.
        let bytes: Arc<[u8]> = std::fs::read(write_png(&dir, "clip.png", (20, 30, 230)))
            .unwrap()
            .into();
        assert_eq!(run_search(&lib, &ImageSource::Png(bytes)).unwrap(), vec![5]);
        // A file that is not an image is a clear error, not a panic.
        let bad = dir.join("notes.txt");
        std::fs::write(&bad, "hello").unwrap();
        assert!(run_search(&lib, &ImageSource::File(bad)).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_state_shows_ranked_results_as_the_live_query_and_clears_them() {
        let (lib, dir) = palette_library("imgsearch-state");
        let mut s = DesktopState {
            live_library: Some(Arc::clone(&lib)),
            active_view: crate::state::ActiveView::SetDetail,
            active_folder: Some(phoenix_core::FolderId(2)),
            filter_popover_open: false,
            ..DesktopState::default()
        };
        s.filter_ui.menu = Some(crate::header_menus::HeaderMenu::ImageSearch);
        let png = write_png(&dir, "query.png", (235, 30, 30));
        s.start_image_search(ImageSource::File(png));
        assert!(!s.filter_ui.image_busy);
        assert_eq!(
            s.active_view,
            crate::state::ActiveView::AllItems,
            "results span the whole library"
        );
        assert_eq!(s.active_folder, None);
        let shown: Vec<u32> = (0..s.store.len())
            .filter_map(|i| s.store.get(i))
            .map(|i| i.id.0)
            .collect();
        assert_eq!(
            shown,
            vec![4, 3],
            "the grid shows exactly the ranked ids, best first"
        );
        assert!(s.image_search_active() && s.extra.has_predicates());
        assert!(
            crate::header::filters_active(&s),
            "the chip strip counts it as a filter"
        );
        // Other filters narrow the ranked set and keep its order.
        s.filter.min_rating = Some(0);
        s.extra.size_bytes.max = Some(500);
        s.refresh_live_query();
        assert!(s.store.len() <= 2);
        // Clearing returns to the normal list, and to the folder the results replaced.
        s.clear_image_search();
        assert!(!s.image_search_active());
        assert_eq!(s.active_view, crate::state::ActiveView::SetDetail);
        assert_eq!(s.active_folder, Some(phoenix_core::FolderId(2)));
        // A search with nothing similar reports it and shows no results.
        let blank = write_png(&dir, "none.png", (250, 250, 250));
        s.extra.size_bytes = crate::filters::Span::default();
        s.start_image_search(ImageSource::File(blank));
        assert!(!s.image_search_active());
        assert_eq!(
            s.filter_ui.image_note.as_deref(),
            Some("No similar items found in this library")
        );
        // Without a library the panel explains instead of failing silently.
        let mut none = DesktopState::default();
        none.start_image_search(ImageSource::Png(Arc::from(Vec::<u8>::new())));
        assert!(none.filter_ui.image_note.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn red_descriptor(width: u32, height: u32) -> Descriptor {
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba([235, 30, 30, 255]),
        ));
        Descriptor::from_image(&img).expect("descriptor")
    }

    #[test]
    fn an_exact_duplicate_survives_a_pool_far_larger_than_the_candidate_cap() {
        let (lib, dir) = crate::library::tests::seeded_library("imgsearch-dup");
        crate::library::tests::seed_many_items(&lib, 30_000);
        {
            let conn = rusqlite::Connection::open(dir.join("phoenix.db")).expect("db");
            conn.execute_batch(
                "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                         SELECT id, 0, 235, 30, 30, 0.9, 0 FROM items WHERE id >= 1000;
                     -- every bulk item is 4:3; item 1001 is the 16:9 duplicate of the query
                     UPDATE items SET width = 1600, height = 900 WHERE id = 1001;",
            )
            .expect("seed palettes");
        }
        crate::library::tests::install_catalog(&lib);
        let query = red_descriptor(160, 90);
        let picked = cheap_candidates(&lib, &query, None, &|| false).expect("candidates");
        assert_eq!(
            picked.len(),
            CANDIDATE_CAP,
            "30k items share the colour, the cap bites"
        );
        assert!(
            picked.contains(&1001),
            "the duplicate must not be thinned away by a blind stride over the pool"
        );
        // Item 1001 sits on an odd slot: a `step_by(3)` sample would have skipped it.
        let slot = lib
            .with_fresh_catalog(|cat| cat.slot_of(1001))
            .unwrap()
            .unwrap();
        assert_ne!(slot % 3, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stale_catalog_reports_a_busy_index_never_no_matches() {
        let (lib, dir) = palette_library("imgsearch-busy-index");
        let query = red_descriptor(64, 64);
        // Someone else (the daemon) commits: the catalog's version stamp no longer matches.
        rusqlite::Connection::open(dir.join("phoenix.db"))
            .expect("db")
            .execute("UPDATE items SET name = 'moved' WHERE id = 1", [])
            .expect("foreign write");
        let outcome = rank_library(&lib, &query, None, &|| false).expect("not cancelled");
        let message = outcome.expect_err("a stale index is an error, not an empty result");
        assert!(message.contains("busy"), "{message}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cancelled_search_stops_between_stages_and_returns_nothing() {
        let (lib, dir) = palette_library("imgsearch-cancel");
        let query = red_descriptor(64, 64);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        // Cancelled from the very first check.
        assert!(rank_library(&lib, &query, None, &|| true).is_none());
        // Cancelled after the candidate stage: no later stage may produce a result.
        let late = || calls.fetch_add(1, Ordering::SeqCst) >= 2;
        assert!(rank_library(&lib, &query, None, &late).is_none());
        // Not cancelled: the same search completes with the red items.
        let done = rank_library(&lib, &query, None, &|| false)
            .expect("completes")
            .expect("ranked");
        assert!(done.contains(&3) && done.contains(&4));
        // The generation counter is what a running worker polls.
        let mut s = DesktopState::default();
        let before = s.filter_ui.image_generation.load(Ordering::SeqCst);
        s.cancel_image_search();
        let after = s.filter_ui.image_generation.load(Ordering::SeqCst);
        assert_ne!(before, after);
        assert_eq!(after, s.image_search_token);
        // Starting a search, clearing the results, and Reset All each move it on.
        s.filter_ui.image_busy = true;
        s.clear_image_search();
        assert!(!s.filter_ui.image_busy);
        assert_ne!(s.filter_ui.image_generation.load(Ordering::SeqCst), after);
        let mid = s.filter_ui.image_generation.load(Ordering::SeqCst);
        s.filter_ui.image_busy = true;
        s.clear_all_filters();
        assert_ne!(s.filter_ui.image_generation.load(Ordering::SeqCst), mid);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stale_search_is_discarded_even_if_it_finishes() {
        let (lib, dir) = palette_library("imgsearch-stale");
        let mut s = DesktopState {
            live_library: Some(Arc::clone(&lib)),
            ..DesktopState::default()
        };
        let png = write_png(&dir, "query.png", (235, 30, 30));
        s.start_image_search(ImageSource::File(png));
        assert!(s.image_search_active());
        s.clear_image_search();
        // A result that lands after the clear belongs to a dead token.
        INBOX
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap()
            .push(Finished {
                token: 1,
                label: "late".into(),
                result: Ok(vec![3]),
            });
        s.drain_image_search();
        assert!(
            !s.image_search_active(),
            "a superseded result must not reappear"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
