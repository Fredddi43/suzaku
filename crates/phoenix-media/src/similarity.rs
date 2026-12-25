//! Shared desktop and daemon image search. Catalog adapters supply active IDs, palettes and
//! thumbnail paths. Tier weights, truncation, tie breaks, pHash and grid scoring live here.
use crate::hash::{compute_phash_rgba, hamming_distance};
use crate::palette::{OkLab, extract_palette_rgba, oklab_distance, srgb_to_oklab};
use image::DynamicImage;
use phoenix_core::ColorSwatch;
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Candidates kept after the in-RAM colour-bin pass.
pub const CANDIDATE_CAP: usize = 12_000;
/// How loosely a query colour matches candidate palette bins (see `CustomColor::bins`).
const CANDIDATE_TOLERANCE: u8 = 30;
/// Candidates whose thumbnails are decoded for the structural comparison.
pub const REFINE_COUNT: usize = 480;
/// Results kept.
pub const RESULT_COUNT: usize = 240;

/// The 8 × 8 mean-colour grid of an already shrunk image.
fn colour_grid(small: &image::RgbaImage) -> Vec<u8> {
    image::imageops::resize(small, 8, 8, image::imageops::FilterType::Triangle)
        .pixels()
        .flat_map(|p| [p.0[0], p.0[1], p.0[2]])
        .collect()
}

/// What is compared: the colours, a perceptual hash and a coarse colour grid of the query.
#[derive(Debug, Clone)]
pub struct Descriptor {
    pub palette: Vec<ColorSwatch>,
    pub hash: u64,
    pub grid: Vec<u8>,
    /// Width / height of the query image (`0.0` when unknown), a cheap tie-break.
    pub aspect: f32,
}

impl Descriptor {
    /// Describes `img` (downscaled to 128 px first, so a 40 MP photo costs about the same as a
    /// thumbnail).
    pub fn from_image(img: &DynamicImage) -> Option<Self> {
        let small = img.thumbnail(128, 128).to_rgba8();
        let (w, h) = small.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        let palette = extract_palette_rgba(small.as_raw(), w, h, 5);
        let hash = compute_phash_rgba(small.as_raw(), w, h).ok()?;
        // The grid comes from the shrunk copy, never the full-resolution pixels.
        let grid = colour_grid(&small);
        let aspect = img.width() as f32 / img.height().max(1) as f32;
        Some(Self {
            palette,
            hash,
            grid,
            aspect,
        })
    }
}

/// Area-weighted two-way OKLab distance between a query palette and an item's swatches
/// (`0.0` identical, around `0.5` unrelated). Swatches under 4 % of the area are ignored on the
/// item side; an item without a palette scores as unrelated.
pub fn palette_distance(query: &[ColorSwatch], item: &[(u8, u8, u8, f32)]) -> f32 {
    let items: Vec<(OkLab, f32)> = item
        .iter()
        .filter(|s| s.3 >= 0.04)
        .map(|s| (srgb_to_oklab(s.0, s.1, s.2), s.3))
        .collect();
    if query.is_empty() || items.is_empty() {
        return 0.6;
    }
    let q: Vec<(OkLab, f32)> = query
        .iter()
        .map(|s| (srgb_to_oklab(s.r, s.g, s.b), s.ratio.max(0.01)))
        .collect();
    let directed = |from: &[(OkLab, f32)], to: &[(OkLab, f32)]| -> f32 {
        let total: f32 = from.iter().map(|(_, w)| w).sum();
        from.iter()
            .map(|(c, w)| {
                let nearest = to
                    .iter()
                    .map(|(o, _)| oklab_distance(*c, *o))
                    .fold(f32::MAX, f32::min);
                nearest * w
            })
            .sum::<f32>()
            / total.max(f32::EPSILON)
    };
    ((directed(&q, &items) + directed(&items, &q)) * 0.5).min(0.6)
}

/// L1 distance of two 8 × 8 mean-colour grids, `0.0..=1.0`.
pub fn grid_distance(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 1.0;
    }
    let sum: u32 = a
        .iter()
        .zip(b)
        .map(|(x, y)| u32::from(x.abs_diff(*y)))
        .sum();
    sum as f32 / (a.len() as f32 * 255.0)
}

/// The final score of a candidate (lower is more similar): colour, structure and layout.
pub fn combined_score(palette: f32, hash_distance: Option<u32>, grid: Option<f32>) -> f32 {
    let palette_n = (palette / 0.6).clamp(0.0, 1.0);
    match (hash_distance, grid) {
        (Some(h), Some(g)) => 0.40 * palette_n + 0.35 * (h as f32 / 64.0) + 0.25 * g,
        // No thumbnail to decode: rank by colour alone, behind every fully compared candidate
        // that is similarly coloured.
        _ => 0.6 * palette_n + 0.4,
    }
}

/// Decodes a candidate's cached thumbnail and describes it (hash + colour grid).
pub fn describe_thumbnail(path: &std::path::Path) -> Option<(u64, Vec<u8>)> {
    let img = read_preview(path)?;
    let small = img.thumbnail(64, 64).to_rgba8();
    let (w, h) = small.dimensions();
    let hash = compute_phash_rgba(small.as_raw(), w, h).ok()?;
    Some((hash, colour_grid(&small)))
}

/// Tolerances of the three candidate tiers around each query colour: the colour's own bin, its
/// near neighbours, and the loose [`CANDIDATE_TOLERANCE`] ring.
const TIER_TOLERANCES: [u8; 3] = [0, 12, CANDIDATE_TOLERANCE];
/// Penalty of an item with no swatch in any tier of a query colour.
const NO_TIER_PENALTY: f32 = 3.0;
/// Largest aspect-ratio tie-break, kept below one tier step.
const ASPECT_WEIGHT: f32 = 0.05;

/// A small private pool for the decode and scoring work, so a search never queues behind (or in
/// front of) the catalog's own queries on the global rayon pool.
fn search_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 4).clamp(2, 4));
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("suzaku-image-search-{i}"))
            .build()
            .expect("image search pool")
    })
}

/// Thumbnail extensions are unreliable (notably WebP inside .png). Limit both compressed
/// input and decoded allocations, including when the query falls back to an original.
pub fn read_preview(path: &std::path::Path) -> Option<DynamicImage> {
    use image::ImageDecoder;
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 32 * 1024 * 1024 {
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::BufReader::new(file))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(64 * 1024 * 1024);
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    if decoder.total_bytes() > 64 * 1024 * 1024 {
        return None;
    }
    DynamicImage::from_decoder(decoder).ok()
}
fn bins((r, g, b): CustomColorSpec, tolerance: u8) -> Vec<u8> {
    phoenix_core::oklab_bins_within_tolerance(r, g, b, tolerance)
}
/// The query colours that pull candidates in: up to three swatches of 6 % or more of the area
/// (or the dominant one), with weights that sum to one.
fn query_colours(query: &Descriptor) -> Vec<(CustomColorSpec, f32)> {
    let mut chosen: Vec<&ColorSwatch> = query
        .palette
        .iter()
        .filter(|s| s.ratio >= 0.06)
        .take(3)
        .collect();
    if chosen.is_empty() {
        chosen.extend(query.palette.first());
    }
    let total: f32 = chosen.iter().map(|s| s.ratio.max(0.01)).sum();
    chosen
        .into_iter()
        .map(|s| ((s.r, s.g, s.b), s.ratio.max(0.01) / total.max(f32::EPSILON)))
        .collect()
}

type CustomColorSpec = (u8, u8, u8);

/// Each tier is a mask of the 128 OKLab bins.
pub struct CandidateQuery {
    colours: Vec<(f32, [u128; 3])>,
    aspect: f32,
    pub loose: u128,
}
impl CandidateQuery {
    pub fn new(query: &Descriptor) -> Self {
        let colours: Vec<_> = query_colours(query)
            .into_iter()
            .map(|(rgb, weight)| {
                (
                    weight,
                    TIER_TOLERANCES.map(|t| {
                        bins(rgb, t)
                            .into_iter()
                            .fold(0u128, |m, b| m | (1u128 << b))
                    }),
                )
            })
            .collect();
        let loose = colours.iter().fold(0, |m, (_, t)| m | t[2]);
        Self {
            colours,
            aspect: query.aspect,
            loose,
        }
    }
    /// Score only palette matches, bounding the workspace even when every item matches.
    pub fn score_page(
        &self,
        scored: &mut Vec<(f32, u32)>,
        page: impl Iterator<Item = (u32, u128, (u16, u16))>,
    ) {
        scored.extend(
            page.filter_map(|(id, mask, dims)| self.score(mask, dims).map(|score| (score, id))),
        );
        retain_candidates(scored);
    }
    pub fn score(&self, mask: u128, (w, h): (u16, u16)) -> Option<f32> {
        if self.loose & mask == 0 {
            return None;
        }
        let mut total = 0.0;
        for (weight, tiers) in &self.colours {
            let penalty = tiers
                .iter()
                .position(|tier| tier & mask != 0)
                .map_or(NO_TIER_PENALTY, |i| i as f32);
            total += weight * penalty;
        }
        if self.aspect > 0.0 && w > 0 && h > 0 {
            let ratio = f32::from(w) / f32::from(h);
            total += ASPECT_WEIGHT * (ratio / self.aspect).ln().abs().min(1.0);
        }
        Some(total)
    }
}

/// May be applied after each page. Removing lower-ranking rows cannot affect the final top K.
pub fn retain_candidates(scored: &mut Vec<(f32, u32)>) {
    let order = |a: &(f32, u32), b: &(f32, u32)| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1));
    if scored.len() > CANDIDATE_CAP {
        scored.select_nth_unstable_by(CANDIDATE_CAP, order);
        scored.truncate(CANDIDATE_CAP);
    }
}
pub type PaletteRow = (u32, u8, u8, u8, f32);
/// Stage 2: reranks `candidates` by exact OKLab palette distance and returns the best
/// [`REFINE_COUNT`] `(item_id, palette_distance)` pairs for stage-3 thumbnail refinement.
pub fn shortlist_by_palette(
    query: &Descriptor,
    candidates: &[u32],
    rows: Vec<PaletteRow>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<(u32, f32)>> {
    shortlist_by_palette_limit(query, candidates, rows, REFINE_COUNT, cancelled)
}

/// Stage 2 with a caller-specified shortlist cap (clamped to `1..=REFINE_COUNT`).
pub fn shortlist_by_palette_limit(
    query: &Descriptor,
    candidates: &[u32],
    rows: Vec<PaletteRow>,
    limit: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<(u32, f32)>> {
    // 2. Palette distance for every candidate (one batched read).
    let mut by_item: HashMap<u32, Vec<(u8, u8, u8, f32)>> = HashMap::new();
    for (id, r, g, b, ratio) in rows {
        by_item.entry(id).or_default().push((r, g, b, ratio));
    }
    if cancelled() {
        return None;
    }
    let mut scored: Vec<(u32, f32)> = search_pool().install(|| {
        candidates
            .par_iter()
            .map(|id| {
                let swatches = by_item.get(id).map_or(&[][..], Vec::as_slice);
                (*id, palette_distance(&query.palette, swatches))
            })
            .collect()
    });
    if cancelled() {
        return None;
    }
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    scored.truncate(limit.clamp(1, REFINE_COUNT));
    Some(scored)
}

/// Stage 3: decodes thumbnails for `shortlist` in parallel and ranks by combined colour,
/// perceptual-hash, and colour-grid distance, returning at most [`RESULT_COUNT`] item ids.
pub fn refine_by_structure(
    query: &Descriptor,
    shortlist: &[(u32, f32)],
    thumbnail: impl Fn(u32) -> Option<(u64, Vec<u8>)> + Sync,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<u32>> {
    refine_by_structure_limit(query, shortlist, RESULT_COUNT, thumbnail, cancelled)
}

/// Stage 3 with a caller-specified result cap (clamped to `1..=RESULT_COUNT`).
pub fn refine_by_structure_limit(
    query: &Descriptor,
    shortlist: &[(u32, f32)],
    limit: usize,
    thumbnail: impl Fn(u32) -> Option<(u64, Vec<u8>)> + Sync,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<u32>> {
    if cancelled() {
        return None;
    }
    let mut final_scores: Vec<(u32, f32)> = search_pool().install(|| {
        shortlist
            .par_iter()
            .map(|(id, palette)| {
                if cancelled() {
                    // Skip the decode: the whole search is thrown away below.
                    return (*id, f32::MAX);
                }
                let described = thumbnail(*id);
                let (hash_d, grid_d) = match described {
                    Some((hash, grid)) => (
                        Some(hamming_distance(hash, query.hash)),
                        Some(grid_distance(&grid, &query.grid)),
                    ),
                    None => (None, None),
                };
                (*id, combined_score(*palette, hash_d, grid_d))
            })
            .collect()
    });
    if cancelled() {
        return None;
    }
    final_scores.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    Some(
        final_scores
            .into_iter()
            .take(limit.clamp(1, RESULT_COUNT))
            .map(|(id, _)| id)
            .collect(),
    )
}

/// Rerank the candidates by exact palette distance and the best 480 by thumbnail structure.
#[cfg(test)]
pub(crate) fn rank_candidates(
    query: &Descriptor,
    candidates: &[u32],
    rows: Vec<PaletteRow>,
    thumbnail: impl Fn(u32) -> Option<(u64, Vec<u8>)> + Sync,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<u32>> {
    let shortlist = shortlist_by_palette(query, candidates, rows, cancelled)?;
    refine_by_structure(query, &shortlist, thumbnail, cancelled)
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

    fn halves(left: (u8, u8, u8), right: (u8, u8, u8)) -> DynamicImage {
        DynamicImage::ImageRgba8(image::RgbaImage::from_fn(64, 64, |x, _| {
            let c = if x < 32 { left } else { right };
            image::Rgba([c.0, c.1, c.2, 255])
        }))
    }

    #[test]
    fn identical_images_score_zero_and_different_ones_score_worse() {
        let red = Descriptor::from_image(&solid(220, 30, 30)).unwrap();
        let red2 = Descriptor::from_image(&solid(220, 30, 30)).unwrap();
        let blue = Descriptor::from_image(&solid(30, 40, 220)).unwrap();
        assert_eq!(red.hash, red2.hash);
        assert!(grid_distance(&red.grid, &red2.grid) < 0.001);
        let rows = |d: &Descriptor| -> Vec<(u8, u8, u8, f32)> {
            d.palette.iter().map(|s| (s.r, s.g, s.b, s.ratio)).collect()
        };
        let same = palette_distance(&red.palette, &rows(&red2));
        let other = palette_distance(&red.palette, &rows(&blue));
        assert!(same < 0.02, "same colours: {same}");
        assert!(other > same + 0.2, "different colours: {other}");
        let a = combined_score(same, Some(0), Some(0.0));
        let b = combined_score(
            other,
            Some(hamming_distance(red.hash, blue.hash)),
            Some(grid_distance(&red.grid, &blue.grid)),
        );
        assert!(a < b);
        assert!(a < 0.05);
    }

    #[test]
    fn layout_separates_images_with_the_same_colours() {
        let lr = Descriptor::from_image(&halves((250, 250, 250), (10, 10, 10))).unwrap();
        let rl = Descriptor::from_image(&halves((10, 10, 10), (250, 250, 250))).unwrap();
        assert!(
            grid_distance(&lr.grid, &rl.grid) > 0.5,
            "mirrored halves differ in the colour grid"
        );
        let same_palette = palette_distance(
            &lr.palette,
            &rl.palette
                .iter()
                .map(|s| (s.r, s.g, s.b, s.ratio))
                .collect::<Vec<_>>(),
        );
        assert!(same_palette < 0.05, "identical palettes: {same_palette}");
    }

    #[test]
    fn a_candidate_without_a_thumbnail_ranks_behind_a_matching_one() {
        let compared = combined_score(0.05, Some(4), Some(0.05));
        let colour_only = combined_score(0.05, None, None);
        assert!(compared < colour_only);
        assert_eq!(palette_distance(&[], &[(1, 2, 3, 0.5)]), 0.6);
        assert_eq!(grid_distance(&[1, 2], &[1]), 1.0);
    }

    #[test]
    fn candidates_keep_best_even_in_later_pages() {
        let desc = Descriptor::from_image(&solid(235, 30, 30)).unwrap();
        let q = CandidateQuery::new(&desc);
        let mask = 1u128 << crate::palette::srgb_to_oklab_bin(235, 30, 30);
        let mut scores: Vec<_> = (0..30000)
            .map(|id| (q.score(mask, (16, 9)).unwrap(), id))
            .collect();
        retain_candidates(&mut scores);
        scores.push((q.score(mask, (10, 10)).unwrap(), 30000));
        retain_candidates(&mut scores);
        assert_eq!(scores.len(), CANDIDATE_CAP);
        assert!(scores.contains(&(0.0, 30000)));
        assert!(scores.contains(&(scores.iter().map(|v| v.0).fold(0.0, f32::max), 0)));
        assert!(rank_candidates(&desc, &[1], vec![], |_| panic!(), &|| true).is_none());
    }

    #[test]
    fn two_phase_shortlist_and_refine_matches_rank_candidates() {
        let query_img = halves((240, 20, 20), (20, 20, 240));
        let query = Descriptor::from_image(&query_img).unwrap();
        let mirrored = Descriptor::from_image(&halves((20, 20, 240), (240, 20, 20))).unwrap();
        let candidates: Vec<u32> = (1..=600).collect();
        let rows: Vec<PaletteRow> = candidates
            .iter()
            .flat_map(|&id| {
                // First 500 share the exact query palette; the rest are green.
                if id <= 500 {
                    vec![(id, 240, 20, 20, 0.5), (id, 20, 20, 240, 0.5)]
                } else {
                    vec![(id, 20, 220, 30, 1.0)]
                }
            })
            .collect();
        let thumb = |id: u32| {
            if id == 17 {
                Some((query.hash, query.grid.clone()))
            } else {
                Some((mirrored.hash, mirrored.grid.clone()))
            }
        };
        let one_shot =
            rank_candidates(&query, &candidates, rows.clone(), thumb, &|| false).unwrap();
        let shortlist = shortlist_by_palette(&query, &candidates, rows, &|| false).unwrap();
        assert_eq!(shortlist.len(), REFINE_COUNT);
        let two_phase = refine_by_structure(&query, &shortlist, thumb, &|| false).unwrap();
        assert_eq!(one_shot, two_phase);
        assert_eq!(two_phase[0], 17, "matching layout ranks first");
        assert!(refine_by_structure(&query, &shortlist, |_| panic!(), &|| true).is_none());
    }
}
