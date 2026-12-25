//! Exact OKLab colour-space conversion, 128-bin quantization, and proportional
//! k-means palette extraction.

use phoenix_core::ColorSwatch;
use phoenix_core::color::srgb_to_oklab_f64;
pub use phoenix_core::color::{
    OkLab, oklab_bins_within_tolerance, oklab_distance, srgb_to_oklab, srgb_to_oklab_bin,
};

/// Extracts a dominant-colour palette from an RGBA image buffer.
///
/// Pixels with alpha `>= 128` are treated as opaque. Opaque pixels are sampled
/// deterministically and proportionally to the opaque population (one jittered
/// sample per block of ranks, capped at [`MAX_SAMPLES`] samples), clustered in
/// OKLab space with deterministic farthest-point seeding followed by k-means,
/// and clusters closer than [`MERGE_EPS`] in OKLab distance are merged.
/// Returns up to `max_swatches` swatches sorted by descending `ratio`, with
/// ratios proportional to opaque pixel counts and summing to `1.0`.
pub fn extract_palette_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    max_swatches: usize,
) -> Vec<ColorSwatch> {
    if max_swatches == 0 || width == 0 || height == 0 {
        return Vec::new();
    }
    let (w, h) = (width as usize, height as usize);
    let Some(needed) = w.checked_mul(h).and_then(|t| t.checked_mul(4)) else {
        return Vec::new();
    };
    if needed > rgba.len() {
        return Vec::new();
    }

    // Deterministic stratified sampling proportional to the opaque population:
    // count the opaque pixels, split their row-major ranks into blocks of
    // `step`, and take one sample per block at a deterministic jittered offset.
    // Jittering (rather than a fixed grid or a fixed comb) keeps sampling
    // proportional to opaque area without aliasing with any row or column
    // period, for any transparency layout.
    let rgba = &rgba[..needed];
    let opaque_count = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] >= 128)
        .count();
    if opaque_count == 0 {
        return Vec::new();
    }
    let step = opaque_count.div_ceil(MAX_SAMPLES).max(1);
    let mut samples: Vec<[u8; 3]> = Vec::new();
    let mut next = jitter_offset(0, step);
    let mut seen = 0usize;
    for px in rgba.as_chunks::<4>().0 {
        if px[3] >= 128 {
            if seen == next {
                samples.push([px[0], px[1], px[2]]);
                if samples.len() >= MAX_SAMPLES {
                    break;
                }
                let block = samples.len();
                next = block * step + jitter_offset(block, step);
            }
            seen += 1;
        }
    }
    let sample_count = samples.len();
    if sample_count == 1 {
        let [r, g, b] = samples[0];
        return vec![ColorSwatch {
            r,
            g,
            b,
            ratio: 1.0,
            oklab_bin: srgb_to_oklab_bin(r, g, b),
        }];
    }

    let labs: Vec<(f64, f64, f64)> = samples
        .iter()
        .map(|&[r, g, b]| srgb_to_oklab_f64(r, g, b))
        .collect();
    let centroid_count = max_swatches.min(sample_count);
    let mut centroids = farthest_point_seeds(&labs, centroid_count);

    // Lloyd's k-means refinement until assignments stabilize.
    let mut assignments = vec![0usize; sample_count];
    for _ in 0..KMEANS_MAX_ITER {
        let mut changed = false;
        for (i, p) in labs.iter().enumerate() {
            let mut best = assignments[i];
            let mut best_d = ok_dist2(*p, centroids[best]);
            for (ci, c) in centroids.iter().enumerate() {
                let d = ok_dist2(*p, *c);
                if d < best_d {
                    best_d = d;
                    best = ci;
                }
            }
            if best != assignments[i] {
                assignments[i] = best;
                changed = true;
            }
        }
        if !changed {
            break;
        }
        let mut sums = vec![[0.0f64; 3]; centroids.len()];
        let mut counts = vec![0usize; centroids.len()];
        for (i, p) in labs.iter().enumerate() {
            let c = assignments[i];
            sums[c][0] += p.0;
            sums[c][1] += p.1;
            sums[c][2] += p.2;
            counts[c] += 1;
        }
        // Reseed empty clusters at the point farthest from any centroid.
        let mut reseeds = vec![usize::MAX; centroids.len()];
        for (ci, _) in centroids.iter().enumerate() {
            if counts[ci] == 0 {
                let (_, idx) = farthest_from_centroids(&labs, &centroids);
                reseeds[ci] = idx;
            }
        }
        for (ci, c) in centroids.iter_mut().enumerate() {
            if reseeds[ci] != usize::MAX {
                *c = labs[reseeds[ci]];
            } else {
                let n = counts[ci] as f64;
                *c = (sums[ci][0] / n, sums[ci][1] / n, sums[ci][2] / n);
            }
        }
    }

    // Aggregate per-cluster means and drop any cluster left empty.
    let mut clusters: Vec<ClusterStat> = Vec::with_capacity(centroids.len());
    for (ci, &lab) in centroids.iter().enumerate() {
        let mut sum_r = 0.0f64;
        let mut sum_g = 0.0f64;
        let mut sum_b = 0.0f64;
        let mut count = 0usize;
        for (i, px) in samples.iter().enumerate() {
            if assignments[i] == ci {
                sum_r += f64::from(px[0]);
                sum_g += f64::from(px[1]);
                sum_b += f64::from(px[2]);
                count += 1;
            }
        }
        if count > 0 {
            clusters.push(ClusterStat {
                r: sum_r / count as f64,
                g: sum_g / count as f64,
                b: sum_b / count as f64,
                lab,
                count,
            });
        }
    }

    // Merge near-identical clusters (largest first) into one perceptual colour.
    clusters.sort_by_key(|c| std::cmp::Reverse(c.count));
    let mut merged: Vec<ClusterStat> = Vec::with_capacity(clusters.len());
    for c in clusters {
        let mut absorbed = false;
        for m in &mut merged {
            let dl = m.lab.0 - c.lab.0;
            let da = m.lab.1 - c.lab.1;
            let db = m.lab.2 - c.lab.2;
            if (dl * dl + da * da + db * db).sqrt() < MERGE_EPS {
                let total = m.count + c.count;
                m.r = (m.r * m.count as f64 + c.r * c.count as f64) / total as f64;
                m.g = (m.g * m.count as f64 + c.g * c.count as f64) / total as f64;
                m.b = (m.b * m.count as f64 + c.b * c.count as f64) / total as f64;
                m.lab.0 = (m.lab.0 * m.count as f64 + c.lab.0 * c.count as f64) / total as f64;
                m.lab.1 = (m.lab.1 * m.count as f64 + c.lab.1 * c.count as f64) / total as f64;
                m.lab.2 = (m.lab.2 * m.count as f64 + c.lab.2 * c.count as f64) / total as f64;
                m.count = total;
                absorbed = true;
                break;
            }
        }
        if !absorbed {
            merged.push(c);
        }
    }

    let mut swatches: Vec<ColorSwatch> = merged
        .into_iter()
        .map(|c| {
            let r = (c.r + 0.5).floor() as u8;
            let g = (c.g + 0.5).floor() as u8;
            let b = (c.b + 0.5).floor() as u8;
            ColorSwatch {
                r,
                g,
                b,
                ratio: c.count as f32 / sample_count as f32,
                oklab_bin: srgb_to_oklab_bin(r, g, b),
            }
        })
        .collect();
    swatches.sort_by(|a, b| {
        b.ratio
            .total_cmp(&a.ratio)
            .then_with(|| (a.r, a.g, a.b).cmp(&(b.r, b.g, b.b)))
    });
    swatches
}

/// Normalizes swatch ratios to `0.0..=1.0`, re-stamping each swatch's OKLab
/// bin. Empty and zero-sum slices are handled safely (ratios become `0.0`).
#[cfg(test)]
pub(crate) fn normalize_swatches(mut swatches: Vec<ColorSwatch>) -> Vec<ColorSwatch> {
    let sum: f32 = swatches.iter().map(|s| s.ratio.max(0.0)).sum();
    for s in &mut swatches {
        s.ratio = if sum > 0.0 {
            s.ratio.max(0.0) / sum
        } else {
            0.0
        };
        s.oklab_bin = srgb_to_oklab_bin(s.r, s.g, s.b);
    }
    swatches
}

/// Upper bound on sampled opaque pixels used by [`extract_palette_rgba`].
const MAX_SAMPLES: usize = 8192;

/// OKLab Euclidean distance below which clusters are merged as one colour.
const MERGE_EPS: f64 = 0.02;

/// Maximum k-means refinement iterations.
const KMEANS_MAX_ITER: usize = 32;

struct ClusterStat {
    r: f64,
    g: f64,
    b: f64,
    lab: (f64, f64, f64),
    count: usize,
}

/// Deterministic farthest-point seeding: the first seed is the first sample;
/// each following seed is the sample farthest from every seed chosen so far
/// (ties broken by sample order). Stops early once no sample is farther than
/// an existing seed.
fn farthest_point_seeds(labs: &[(f64, f64, f64)], count: usize) -> Vec<(f64, f64, f64)> {
    let mut seeds: Vec<(f64, f64, f64)> = Vec::with_capacity(count);
    seeds.push(labs[0]);
    while seeds.len() < count {
        let (d, idx) = farthest_from_centroids(labs, &seeds);
        if d == 0.0 {
            break;
        }
        seeds.push(labs[idx]);
    }
    seeds
}

fn farthest_from_centroids(
    labs: &[(f64, f64, f64)],
    centroids: &[(f64, f64, f64)],
) -> (f64, usize) {
    let mut best_d = -1.0f64;
    let mut best_idx = 0usize;
    for (i, p) in labs.iter().enumerate() {
        let mut min_d = f64::INFINITY;
        for c in centroids {
            let d = ok_dist2(*p, *c);
            if d < min_d {
                min_d = d;
            }
        }
        if min_d > best_d {
            best_d = min_d;
            best_idx = i;
        }
    }
    (best_d, best_idx)
}

fn ok_dist2(a: (f64, f64, f64), b: (f64, f64, f64)) -> f64 {
    let dl = a.0 - b.0;
    let da = a.1 - b.1;
    let db = a.2 - b.2;
    dl * dl + da * da + db * db
}

/// Smallest in-block sample offset for [`extract_palette_rgba`]: a splitmix64
/// finalizer over the block index, reduced mod `step`. Deterministic and
/// structure-blind, so sampled positions never align with row or column
/// periods regardless of transparency layout.
fn jitter_offset(block: usize, step: usize) -> usize {
    let mut x = block as u64;
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x as usize) % step
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_oklab_close(actual: OkLab, expected: (f64, f64, f64), tolerance: f32) {
        assert!(
            (actual.l - expected.0 as f32).abs() <= tolerance,
            "L mismatch: {} vs {}",
            actual.l,
            expected.0
        );
        assert!(
            (actual.a - expected.1 as f32).abs() <= tolerance,
            "a mismatch: {} vs {}",
            actual.a,
            expected.1
        );
        assert!(
            (actual.b - expected.2 as f32).abs() <= tolerance,
            "b mismatch: {} vs {}",
            actual.b,
            expected.2
        );
    }

    #[test]
    fn srgb_to_oklab_reference_values() {
        // Published reference values (Ottosson's updated matrices, D65 whitepoint).
        assert_oklab_close(srgb_to_oklab(255, 255, 255), (1.0, 0.0, 0.0), 1e-4);
        assert_oklab_close(srgb_to_oklab(0, 0, 0), (0.0, 0.0, 0.0), 1e-4);
        assert_oklab_close(
            srgb_to_oklab(255, 0, 0),
            (0.627955, 0.224863, 0.125846),
            2e-4,
        );
        assert_oklab_close(
            srgb_to_oklab(0, 255, 0),
            (0.86644, -0.233888, 0.179498),
            2e-4,
        );
        assert_oklab_close(
            srgb_to_oklab(0, 0, 255),
            (0.452014, -0.032457, -0.311528),
            2e-4,
        );
        assert_oklab_close(
            srgb_to_oklab(0, 255, 255),
            (0.905399, -0.149444, -0.039398),
            2e-4,
        );
        assert_oklab_close(
            srgb_to_oklab(255, 0, 255),
            (0.701674, 0.274566, -0.169156),
            2e-4,
        );
        assert_oklab_close(
            srgb_to_oklab(255, 255, 0),
            (0.967983, -0.071369, 0.19857),
            2e-4,
        );
    }

    #[test]
    fn oklab_distance_is_euclidean() {
        assert_eq!(
            oklab_distance(srgb_to_oklab(255, 0, 0), srgb_to_oklab(255, 0, 0)),
            0.0
        );
        let white = srgb_to_oklab(255, 255, 255);
        let black = srgb_to_oklab(0, 0, 0);
        assert!((oklab_distance(white, black) - 1.0).abs() < 1e-4);
        let red = srgb_to_oklab(255, 0, 0);
        let blue = srgb_to_oklab(0, 0, 255);
        assert_eq!(oklab_distance(red, blue), oklab_distance(blue, red));
    }

    #[test]
    fn oklab_bin_bounds_and_layout() {
        // All bins stay within 0..=127 for a wide deterministic sweep plus edges.
        for r in (0..=255).step_by(17) {
            for g in (0..=255).step_by(17) {
                for b in (0..=255).step_by(17) {
                    let bin = srgb_to_oklab_bin(r, g, b);
                    assert!(bin <= 127, "bin {} out of range for ({r},{g},{b})", bin);
                }
            }
        }
        for &(r, g, b) in &[
            (0u8, 0u8, 0u8),
            (255, 255, 255),
            (255, 0, 0),
            (0, 255, 0),
            (0, 0, 255),
            (1, 2, 3),
            (254, 253, 252),
        ] {
            let bin = srgb_to_oklab_bin(r, g, b);
            assert!(bin <= 127, "bin {} out of range for ({r},{g},{b})", bin);
        }

        // Exact packing: 2-bit L << 5 | 3-bit a << 2 | 2-bit b.
        assert_eq!(srgb_to_oklab_bin(255, 255, 255), 114); // L=1 -> 3, a=0 -> 4, b=0 -> 2
        assert_eq!(srgb_to_oklab_bin(0, 0, 0), 18);
        assert_eq!(srgb_to_oklab_bin(255, 0, 0), 90);
        assert_eq!(srgb_to_oklab_bin(0, 255, 0), 102);
        assert_eq!(srgb_to_oklab_bin(0, 0, 255), 44);
        assert_eq!(srgb_to_oklab_bin(128, 128, 128), 82);
        assert_eq!(srgb_to_oklab_bin(10, 20, 30), 13);

        // Light vs. dark separation in the top bits.
        assert_eq!(srgb_to_oklab_bin(250, 250, 250) >> 5, 3);
        assert_eq!(srgb_to_oklab_bin(5, 5, 5) >> 5, 0);
    }

    #[test]
    fn extract_palette_two_color_ratio() {
        const W: u32 = 100;
        const H: u32 = 100;
        let mut rgba = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let i = (y * W + x) as usize * 4;
                let (r, g, b) = if y < 70 { (255, 0, 0) } else { (0, 255, 0) };
                rgba[i..i + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
        // Ask for more swatches than the image holds; the extractor must still
        // return the two true colours at ~0.70 / ~0.30.
        let pal = extract_palette_rgba(&rgba, W, H, 5);
        assert_eq!(pal.len(), 2, "expected 2 merged swatches, got {:?}", pal);
        assert!(
            (pal[0].ratio - 0.70).abs() < 0.01,
            "largest ratio {} != ~0.70",
            pal[0].ratio
        );
        assert!(
            (pal[1].ratio - 0.30).abs() < 0.01,
            "second ratio {} != ~0.30",
            pal[1].ratio
        );
        assert!(
            (pal[0].ratio + pal[1].ratio - 1.0).abs() < 1e-5,
            "ratios must sum to 1.0"
        );
        assert_eq!(pal[0].r, 255);
        assert_eq!(pal[0].g, 0);
        assert!(pal[0].oklab_bin <= 127);
        assert_eq!(pal[1].r, 0);
        assert_eq!(pal[1].g, 255);
    }

    #[test]
    fn extract_palette_single_color() {
        let rgba = vec![10u8, 20, 30, 255];
        let pal = extract_palette_rgba(&rgba, 1, 1, 5);
        assert_eq!(pal.len(), 1);
        assert_eq!((pal[0].r, pal[0].g, pal[0].b), (10, 20, 30));
        assert_eq!(pal[0].ratio, 1.0);
        assert_eq!(pal[0].oklab_bin, srgb_to_oklab_bin(10, 20, 30));
    }

    #[test]
    fn extract_palette_transparent_ignored() {
        // Column of 8 pixels: top 4 opaque red, bottom 4 fully transparent.
        let mut rgba = vec![0u8; 8 * 4];
        for y in 0..4 {
            let i = y * 4;
            rgba[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
        }
        let pal = extract_palette_rgba(&rgba, 1, 8, 5);
        assert_eq!(pal.len(), 1);
        assert_eq!(pal[0].ratio, 1.0);
        assert_eq!((pal[0].r, pal[0].g, pal[0].b), (255, 0, 0));

        // Half-transparent pixels (alpha < 128) are not opaque either.
        let mut rgba = vec![0u8; 8 * 4];
        for y in 0..4 {
            let i = y * 4;
            rgba[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
        }
        for y in 4..8 {
            let i = y * 4;
            rgba[i..i + 4].copy_from_slice(&[0, 0, 255, 127]);
        }
        let pal = extract_palette_rgba(&rgba, 1, 8, 5);
        assert_eq!(pal.len(), 1);
        assert_eq!((pal[0].r, pal[0].g, pal[0].b), (255, 0, 0));
    }

    #[test]
    fn extract_palette_empty_and_invalid_inputs() {
        assert!(extract_palette_rgba(&[], 0, 0, 5).is_empty());
        assert!(extract_palette_rgba(&[], 100, 100, 5).is_empty());
        assert!(extract_palette_rgba(&[1, 2, 3, 4], 10, 10, 5).is_empty());
        assert!(extract_palette_rgba(&[1, 2, 3, 4], 1, 1, 0).is_empty());
        assert!(extract_palette_rgba(&[1, 2, 3, 4], 0, 5, 5).is_empty());
        assert!(extract_palette_rgba(&[0, 0, 0, 0], 1, 1, 5).is_empty());
    }

    #[test]
    fn extract_palette_sparse_transparency_never_empties() {
        // 128x128 with every even/even pixel transparent (alpha 0) and every
        // other pixel opaque red: sampling must still find the opaque red.
        const W: u32 = 128;
        const H: u32 = 128;
        let mut rgba = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let i = (y * W + x) as usize * 4;
                let transparent = y % 2 == 0 && x % 2 == 0;
                rgba[i..i + 4].copy_from_slice(if transparent {
                    &[0, 0, 0, 0]
                } else {
                    &[255, 0, 0, 255]
                });
            }
        }
        let pal = extract_palette_rgba(&rgba, W, H, 5);
        assert_eq!(
            pal.len(),
            1,
            "sparse transparency must still find opaque red"
        );
        assert_eq!((pal[0].r, pal[0].g, pal[0].b), (255, 0, 0));
        assert_eq!(pal[0].ratio, 1.0);
    }

    #[test]
    fn extract_palette_sparse_alpha_proportional_to_population() {
        // 128x128: every even/even pixel is transparent except (0,0), which is
        // opaque blue; every other pixel is opaque red (~75% of the image is
        // opaque red). Sampling must track the opaque population: red dominant,
        // with the solitary blue near zero — never a single blue swatch at 1.0.
        const W: u32 = 128;
        const H: u32 = 128;
        let mut rgba = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let i = (y * W + x) as usize * 4;
                let even = y % 2 == 0 && x % 2 == 0;
                if even && (x != 0 || y != 0) {
                    rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
                } else if even {
                    rgba[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
                } else {
                    rgba[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
                }
            }
        }
        let pal = extract_palette_rgba(&rgba, W, H, 5);
        assert!(!pal.is_empty());
        // Red dominates; the solitary blue (0.008% of the population) may be
        // sampled as a negligible swatch or missed entirely, but must never be
        // reported as the dominant colour.
        assert_eq!((pal[0].r, pal[0].g, pal[0].b), (255, 0, 0));
        assert!(pal[0].ratio > 0.99, "red ratio {}", pal[0].ratio);
        for s in &pal[1..] {
            assert_eq!((s.r, s.g, s.b), (0, 0, 255));
        }
    }

    #[test]
    fn extract_palette_column_stripes_no_aliasing() {
        // 256x256 fully opaque vertical stripes: even columns red, odd columns
        // blue. A naive every-8th-pixel subsample lands on even columns only
        // and reports a single red swatch with ratio 1.0. Jittered stratified
        // sampling must cover both column residues ~50/50.
        const W: u32 = 256;
        const H: u32 = 256;
        let mut rgba = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let i = (y * W + x) as usize * 4;
                let (r, g, b) = if x % 2 == 0 { (255, 0, 0) } else { (0, 0, 255) };
                rgba[i..i + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
        let pal = extract_palette_rgba(&rgba, W, H, 5);
        assert_eq!(pal.len(), 2, "both stripe colours, got {:?}", pal);
        assert!((pal[0].ratio - 0.50).abs() < 0.01, "{}", pal[0].ratio);
        assert!((pal[1].ratio - 0.50).abs() < 0.01, "{}", pal[1].ratio);
    }

    #[test]
    fn extract_palette_opaque_run_aliasing() {
        // 256x256 where columns 210..255 are transparent, so each row's opaque
        // run is 210 pixels; every 7th opaque column is blue, the rest red.
        // A fixed step of 7 (coprime to 256) would align with the 210-column
        // run period and sample only blue. Jittered stratification must keep
        // the true ~86% red / ~14% blue split.
        const W: u32 = 256;
        const H: u32 = 256;
        let mut rgba = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let i = (y * W + x) as usize * 4;
                if x >= 210 {
                    rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
                } else if x % 7 == 0 {
                    rgba[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
                } else {
                    rgba[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
                }
            }
        }
        let pal = extract_palette_rgba(&rgba, W, H, 5);
        assert_eq!(pal.len(), 2, "red must dominate, got {:?}", pal);
        assert_eq!((pal[0].r, pal[0].g, pal[0].b), (255, 0, 0));
        assert!((pal[0].ratio - 0.857).abs() < 0.02, "{}", pal[0].ratio);
        assert_eq!((pal[1].r, pal[1].g, pal[1].b), (0, 0, 255));
        assert!((pal[1].ratio - 0.143).abs() < 0.02, "{}", pal[1].ratio);
    }

    #[test]
    fn extract_palette_thin_images_stay_capped_and_proportional() {
        // 1x20000 strip of 70% red / 30% green: subsampling must stay within
        // MAX_SAMPLES and keep ratios ~0.70 / ~0.30.
        const H: usize = 20_000;
        let mut rgba = Vec::with_capacity(H * 4);
        for y in 0..H {
            let (r, g, b) = if y < 14_000 { (255, 0, 0) } else { (0, 255, 0) };
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
        let pal = extract_palette_rgba(&rgba, 1, H as u32, 5);
        assert_eq!(pal.len(), 2, "thin two-colour strip, got {:?}", pal);
        assert!((pal[0].ratio - 0.70).abs() < 0.01, "{}", pal[0].ratio);
        assert!((pal[1].ratio - 0.30).abs() < 0.01, "{}", pal[1].ratio);
        assert!(
            (pal[0].ratio + pal[1].ratio - 1.0).abs() < 1e-5,
            "ratios must sum to 1.0"
        );
    }

    #[test]
    fn normalize_swatches_handles_empty_and_zero_sum() {
        assert!(normalize_swatches(Vec::new()).is_empty());

        let zero = normalize_swatches(vec![ColorSwatch {
            r: 1,
            g: 2,
            b: 3,
            ratio: 0.0,
            oklab_bin: 0,
        }]);
        assert_eq!(zero.len(), 1);
        assert_eq!(zero[0].ratio, 0.0);
        assert!(zero[0].ratio.is_finite());

        let neg = normalize_swatches(vec![ColorSwatch {
            r: 255,
            g: 0,
            b: 0,
            ratio: -4.0,
            oklab_bin: 0,
        }]);
        // Negative ratios clamp to zero; no NaN, no panic.
        assert_eq!(neg[0].ratio, 0.0);
        assert!(neg[0].ratio.is_finite());
    }

    #[test]
    fn normalize_swatches_proportional_and_bins() {
        let sw = normalize_swatches(vec![
            ColorSwatch {
                r: 255,
                g: 0,
                b: 0,
                ratio: 3.0,
                oklab_bin: 0,
            },
            ColorSwatch {
                r: 0,
                g: 0,
                b: 255,
                ratio: 1.0,
                oklab_bin: 0,
            },
        ]);
        assert_eq!(sw.len(), 2);
        assert!((sw[0].ratio - 0.75).abs() < 1e-6);
        assert!((sw[1].ratio - 0.25).abs() < 1e-6);
        // Bins are re-stamped from the swatch colour.
        assert_eq!(sw[0].oklab_bin, srgb_to_oklab_bin(255, 0, 0));
        assert_eq!(sw[1].oklab_bin, srgb_to_oklab_bin(0, 0, 255));
    }
}
