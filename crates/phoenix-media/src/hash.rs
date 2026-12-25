//! BLAKE3 exact content hashing + 64-bit DCT perceptual hash + Multi-Index Hashing (MIH)
//! near-duplicate lookup and connected-components near-duplicate clustering (D24).

use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;
use std::path::Path;

use phoenix_core::{ItemId, PhoenixError, Result};

/// Side of the square luminance grid fed to the DCT: images are downscaled to
/// `PHASH_GRID`×`PHASH_GRID` ("32×32") before the transform.
const PHASH_GRID: usize = 32;

/// Side of the top-left low-frequency DCT block kept in the hash.
const PHASH_BITS: usize = 8;

/// Number of AC coefficients (in row-major order, DC excluded) whose significance and sign
/// are packed into the 64 hash bits, two bits per coefficient.
const PHASH_SIGNIFICANT: usize = 32;

/// A coefficient is significant when its magnitude exceeds this fraction of the largest AC
/// magnitude in the 8×8 block.
const PHASH_FRAC: f64 = 0.10;

/// Largest Hamming radius covered by the indexed band-neighborhood candidate search in
/// [`cluster_near_duplicates`]; larger radii fall back to an exact pairwise scan.
const MIH_CLUSTER_RADIUS: u32 = 12;

/// Hamming radius of the strictest near-duplicate preset: resized or re-encoded copies of one
/// image (and the ingest-vs-thumbnail hashes of the same item) stay within it. At most 3, the
/// exact band-match fast path of [`cluster_near_duplicates`].
pub const NEAR_DUPLICATE_STRICT: u32 = 3;
/// Default near-duplicate radius: also catches heavier compression and light crops/edits.
pub const NEAR_DUPLICATE_BALANCED: u32 = 6;
/// Loosest preset, still inside the indexed candidate search radius.
pub const NEAR_DUPLICATE_LOOSE: u32 = 10;

/// Incremental BLAKE3 content hasher for single-pass copy-and-verify streams.
#[derive(Debug, Default)]
pub struct Blake3Hasher(blake3::Hasher);

impl Blake3Hasher {
    pub fn new() -> Self {
        Self(blake3::Hasher::new())
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn finalize(&self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }
}

pub fn blake3_bytes(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

pub fn blake3_file(path: &Path) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    let mut file = std::fs::File::open(path)?;
    std::io::copy(&mut file, &mut hasher)?;
    Ok(*hasher.finalize().as_bytes())
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Multi-Index Hashing (4 x 16-bit bands) with deduplicated hash storage and exact fallback
/// for `max_distance > 3` (where 4-band exact pigeonhole matching is no longer sufficient).
#[derive(Debug, Default)]
pub struct MihIndex {
    hashes: HashMap<ItemId, u64>,
    bands: [HashMap<u16, Vec<ItemId>>; 4],
}

impl MihIndex {
    pub fn insert(&mut self, item_id: ItemId, phash: u64) {
        if self.hashes.contains_key(&item_id) {
            self.remove(item_id);
        }
        self.hashes.insert(item_id, phash);
        for (band, map) in self.bands.iter_mut().enumerate() {
            let key = ((phash >> (band * 16)) & 0xFFFF) as u16;
            map.entry(key).or_default().push(item_id);
        }
    }

    pub fn remove(&mut self, item_id: ItemId) -> bool {
        let Some(old) = self.hashes.remove(&item_id) else {
            return false;
        };
        for (band, map) in self.bands.iter_mut().enumerate() {
            let key = ((old >> (band * 16)) & 0xFFFF) as u16;
            if let Some(bucket) = map.get_mut(&key) {
                bucket.retain(|&id| id != item_id);
                if bucket.is_empty() {
                    map.remove(&key);
                }
            }
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn query_within(&self, phash: u64, max_distance: u32) -> Vec<(ItemId, u32)> {
        let mut hits = Vec::new();
        if max_distance <= MIH_CLUSTER_RADIUS {
            // Pigeonhole guarantee: across 4 disjoint 16-bit bands, any pair within
            // `max_distance` differs by at most `floor(max_distance / 4)` bits in at least 1 band.
            let band_radius = max_distance / 4;
            let mut seen = HashSet::new();
            let mut neighborhood = Vec::with_capacity(neighborhood_size(band_radius));
            for (band, map) in self.bands.iter().enumerate() {
                let key = ((phash >> (band * 16)) & 0xFFFF) as u16;
                neighborhood.clear();
                push_neighborhood(key, band_radius, &mut neighborhood);
                for &probe in &neighborhood {
                    if let Some(bucket) = map.get(&probe) {
                        for &item_id in bucket {
                            if seen.insert(item_id)
                                && let Some(&candidate) = self.hashes.get(&item_id)
                            {
                                let dist = hamming_distance(phash, candidate);
                                if dist <= max_distance {
                                    hits.push((item_id, dist));
                                }
                            }
                        }
                    }
                }
            }
        } else {
            // Exact fallback when max_distance exceeds the 4-band MIH threshold.
            for (&item_id, &candidate) in &self.hashes {
                let dist = hamming_distance(phash, candidate);
                if dist <= max_distance {
                    hits.push((item_id, dist));
                }
            }
        }
        hits.sort_by_key(|&(id, dist)| (dist, id));
        hits
    }

    /// All indexed `(item_id, phash)` pairs, in arbitrary order.
    pub fn iter(&self) -> impl Iterator<Item = (ItemId, u64)> + '_ {
        self.hashes.iter().map(|(&id, &h)| (id, h))
    }
}

fn neighborhood_size(radius: u32) -> usize {
    match radius {
        0 => 1,
        1 => 17,
        2 => 137,
        _ => 697,
    }
}

/// Push `key` and every key within `radius` Hamming bits of it (radius ≤ 3).
fn push_neighborhood(key: u16, radius: u32, out: &mut Vec<u16>) {
    out.push(key);
    if radius >= 1 {
        for b0 in 0..16 {
            out.push(key ^ (1 << b0));
        }
    }
    if radius >= 2 {
        for b0 in 0..16 {
            for b1 in b0 + 1..16 {
                out.push(key ^ (1 << b0) ^ (1 << b1));
            }
        }
    }
    if radius >= 3 {
        for b0 in 0..16 {
            for b1 in b0 + 1..16 {
                for b2 in b1 + 1..16 {
                    out.push(key ^ (1 << b0) ^ (1 << b1) ^ (1 << b2));
                }
            }
        }
    }
}

/// A set of near-duplicate items, as found by [`cluster_near_duplicates`].
///
/// `representative` is the lowest [`ItemId`] in the group; `members` holds every other
/// group member paired with its Hamming distance to the representative, sorted by
/// `(distance, item_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateGroup {
    pub representative: ItemId,
    pub members: Vec<(ItemId, u32)>,
}

/// Connected-components clustering of near-duplicates: two items are linked when their
/// perceptual hashes differ by at most `max_distance` Hamming bits. Only groups with at
/// least two items are returned, sorted by representative [`ItemId`].
///
/// Candidate edges are generated through the MIH bands (a pair within `max_distance`
/// shares a band whose keys differ in at most `ceil(max_distance / 4)` bits; distance ≤ 3
/// needs only an exact band match) and each probed band bucket is iterated in place, so
/// probing is linear in the index when band buckets are well distributed (up to
/// [`MIH_CLUSTER_RADIUS`]): the hash spreads 32 coefficient pairs over four 16-bit keys, so
/// uncorrelated hashes give buckets of ≈ n / 2^16 per band. Items sharing an identical
/// hash are merged first, which bounds duplicate-heavy corpora and the all-zero key case.
/// Correlated corpora concentrate band keys (the significance pattern of the strongest
/// coefficients leaves only 2^8 distinct band-0 keys for photos), making probe cost
/// O(n · n / 2^8) on that band: verifying every candidate edge is inherent to exact
/// Hamming clustering under key concentration. Larger radii fall back to an exact pairwise
/// scan over the distinct hashes.
pub fn cluster_near_duplicates(mih: &MihIndex, max_distance: u32) -> Vec<DuplicateGroup> {
    let mut items: Vec<(ItemId, u64)> = mih.iter().collect();
    items.sort_by_key(|&(id, _)| id);

    let n = items.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], i: usize) -> usize {
        let mut root = i;
        while parent[root] != root {
            root = parent[root];
        }
        let mut cur = i;
        while parent[cur] != root {
            let next = parent[cur];
            parent[cur] = root;
            cur = next;
        }
        root
    }

    // Identical phash => distance 0, so union every duplicate with the first (lowest-id)
    // item of its hash group. Candidate search then runs over one representative per hash.
    let mut first_of: HashMap<u64, usize> = HashMap::new();
    for (idx, &(_, h)) in items.iter().enumerate() {
        if let Some(&rep) = first_of.get(&h) {
            let (ri, rj) = (find(&mut parent, idx), find(&mut parent, rep));
            if ri != rj {
                parent[ri] = rj;
            }
        } else {
            first_of.insert(h, idx);
        }
    }
    let reps: Vec<usize> = (0..n).filter(|&i| first_of[&items[i].1] == i).collect();

    if max_distance <= MIH_CLUSTER_RADIUS {
        // Pigeonhole principle: across 4 disjoint 16-bit bands, any pair within `max_distance`
        // differs by at most `floor(max_distance / 4)` bits in at least one band.
        let band_radius = max_distance / 4;
        // Build deduplicated band buckets over distinct-hash representatives only, so identical
        // hashes never inflate candidate scans and we avoid per-probe HashMap/HashSet work.
        let mut rep_bands: [HashMap<u16, Vec<usize>>; 4] = Default::default();
        for (rep_pos, &item_idx) in reps.iter().enumerate() {
            let phash = items[item_idx].1;
            for (band, map) in rep_bands.iter_mut().enumerate() {
                let key = ((phash >> (band * 16)) & 0xFFFF) as u16;
                map.entry(key).or_default().push(rep_pos);
            }
        }
        let mut neighborhood = Vec::with_capacity(neighborhood_size(band_radius));
        let mut visited_stamp = vec![0u32; reps.len()];
        for (rep_pos, &i) in reps.iter().enumerate() {
            let phash = items[i].1;
            let stamp = (rep_pos + 1) as u32;
            for (band, map) in rep_bands.iter().enumerate() {
                let key = ((phash >> (band * 16)) & 0xFFFF) as u16;
                neighborhood.clear();
                push_neighborhood(key, band_radius, &mut neighborhood);
                for &probe in &neighborhood {
                    if let Some(bucket) = map.get(&probe) {
                        for &other_pos in bucket {
                            if other_pos <= rep_pos || visited_stamp[other_pos] == stamp {
                                continue;
                            }
                            visited_stamp[other_pos] = stamp;
                            let j = reps[other_pos];
                            if hamming_distance(phash, items[j].1) <= max_distance {
                                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                                if ri != rj {
                                    parent[ri] = rj;
                                }
                            }
                        }
                    }
                }
            }
        }
    } else {
        for (a, &i) in reps.iter().enumerate() {
            for &j in &reps[a + 1..] {
                if hamming_distance(items[i].1, items[j].1) <= max_distance {
                    let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                    if ri != rj {
                        parent[ri] = rj;
                    }
                }
            }
        }
    }

    let mut buckets: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        buckets.entry(find(&mut parent, i)).or_default().push(i);
    }

    let mut groups = Vec::new();
    for mut member_idx in buckets.into_values() {
        if member_idx.len() < 2 {
            continue;
        }
        member_idx.sort_unstable();
        let (representative, rep_hash) = items[member_idx[0]];
        let mut members: Vec<(ItemId, u32)> = member_idx[1..]
            .iter()
            .map(|&idx| {
                let (id, phash) = items[idx];
                (id, hamming_distance(rep_hash, phash))
            })
            .collect();
        members.sort_by_key(|&(id, dist)| (dist, id));
        groups.push(DuplicateGroup {
            representative,
            members,
        });
    }
    groups.sort_by_key(|g| g.representative);
    groups
}

/// Perceptual hash (pHash) of an RGBA8 image as a 64-bit value.
///
/// The image is downscaled to 32×32 luminance grayscale, transformed with a separable 2D
/// Type-II DCT, and the 32 lowest-frequency AC coefficients of the top-left 8×8 block (DC
/// excluded) are packed into 64 hash bits: for each coefficient, one bit marks it
/// significant (magnitude above 10% of the largest AC magnitude) and one bit encodes its
/// sign. Flat images have no significant coefficients; they encode their mean luminance
/// level (Gray-coded so nearby solids stay within Hamming tolerance) in the high hash
/// bits. `rgba` must hold at least `width * height * 4` bytes.
pub fn compute_phash_rgba(rgba: &[u8], width: u32, height: u32) -> Result<u64> {
    if width == 0 || height == 0 {
        return Err(PhoenixError::InvalidInput(
            "image dimensions must be non-zero".into(),
        ));
    }
    let width = width as usize;
    let height = height as usize;
    let expected = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| PhoenixError::InvalidInput("image dimensions overflow".into()))?;
    if rgba.len() < expected {
        return Err(PhoenixError::InvalidInput(format!(
            "rgba buffer has {} bytes, expected {} for {width}x{height}",
            rgba.len(),
            expected
        )));
    }

    let grid = downscale_luma(&rgba[..expected], width, height);
    let dct = dct_2d(&grid);

    // Top-left 8x8 low-frequency block, skipping the DC coefficient (row-major index 0).
    let mut max_abs = 0.0f64;
    for k in 1..PHASH_BITS * PHASH_BITS {
        let c = dct[(k / PHASH_BITS) * PHASH_GRID + (k % PHASH_BITS)];
        max_abs = max_abs.max(c.abs());
    }
    // Flat image: no significant AC energy. Encode the mean luminance level in the high
    // hash bits so solid colours remain distinguishable (nothing hashes to zero) and stay
    // close for near-identical solids. The level is Gray-coded so adjacent levels are a
    // single bit apart, and a fixed marker bit keeps the hash non-zero without breaking
    // that adjacency.
    let threshold = max_abs * PHASH_FRAC;
    if threshold < 1e-6 {
        let mean = grid.iter().sum::<f64>() / (PHASH_GRID * PHASH_GRID) as f64;
        let level = ((mean.clamp(0.0, 255.0) / 4.0).round() as u64).min(63);
        let gray = level ^ (level >> 1);
        return Ok((0x40 | gray) << 56);
    }
    // Relative threshold: a coefficient is significant when it carries a substantial
    // fraction of the strongest AC energy, keeping the hash insensitive to tiny rounding
    // residuals and to slight noise/brightness perturbations.
    let mut hash = 0u64;
    for k in 1..=PHASH_SIGNIFICANT {
        let c = dct[(k / PHASH_BITS) * PHASH_GRID + (k % PHASH_BITS)];
        let i = (k - 1) * 2;
        if c.abs() > threshold {
            hash |= 1u64 << i;
            if c > 0.0 {
                hash |= 1u64 << (i + 1);
            }
        }
    }
    Ok(hash)
}

/// Perceptual hash of an image file on disk. The image is decoded with the `image` crate
/// (PNG/JPEG/WebP/GIF) and hashed as RGBA.
#[cfg(test)]
pub(crate) fn compute_phash_file(path: &Path) -> Result<u64> {
    let decoded = image::ImageReader::open(path)?.decode().map_err(|e| {
        PhoenixError::InvalidInput(format!("failed to decode {}: {e}", path.display()))
    })?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    compute_phash_rgba(rgba.as_raw(), width, height)
}

/// Downscale `width`×`height` RGBA to a `PHASH_GRID`×`PHASH_GRID` luminance grid by area
/// averaging. Each axis is handled independently: an axis that is smaller than the grid
/// falls back to nearest-neighbour sampling along that axis only, while the other axis
/// keeps averaging.
fn downscale_luma(rgba: &[u8], width: usize, height: usize) -> [f64; PHASH_GRID * PHASH_GRID] {
    let mut grid = [0.0f64; PHASH_GRID * PHASH_GRID];
    for oy in 0..PHASH_GRID {
        let mut y0 = oy * height / PHASH_GRID;
        let mut y1 = if oy + 1 == PHASH_GRID {
            height
        } else {
            (oy + 1) * height / PHASH_GRID
        };
        if y1 <= y0 {
            let sy = (((oy as f64 + 0.5) * height as f64) / PHASH_GRID as f64) as usize;
            y0 = sy.min(height - 1);
            y1 = y0 + 1;
        }
        for ox in 0..PHASH_GRID {
            let mut x0 = ox * width / PHASH_GRID;
            let mut x1 = if ox + 1 == PHASH_GRID {
                width
            } else {
                (ox + 1) * width / PHASH_GRID
            };
            if x1 <= x0 {
                let sx = (((ox as f64 + 0.5) * width as f64) / PHASH_GRID as f64) as usize;
                x0 = sx.min(width - 1);
                x1 = x0 + 1;
            }
            let mut sum = 0.0f64;
            let mut count = 0u64;
            for y in y0..y1 {
                let row = y * width;
                for x in x0..x1 {
                    sum += luma(&rgba[(row + x) * 4..]);
                    count += 1;
                }
            }
            grid[oy * PHASH_GRID + ox] = sum / count as f64;
        }
    }
    grid
}

/// Rec. 601 luma of one RGBA pixel.
#[inline]
fn luma(pixel: &[u8]) -> f64 {
    0.299 * pixel[0] as f64 + 0.587 * pixel[1] as f64 + 0.114 * pixel[2] as f64
}

/// Separable 2D Type-II DCT of a `PHASH_GRID`×`PHASH_GRID` block.
fn dct_2d(input: &[f64; PHASH_GRID * PHASH_GRID]) -> [f64; PHASH_GRID * PHASH_GRID] {
    let n = PHASH_GRID as f64;
    let mut cos_table = [[0.0f64; PHASH_GRID]; PHASH_GRID];
    for (k, row) in cos_table.iter_mut().enumerate() {
        for (i, v) in row.iter_mut().enumerate() {
            *v = ((2.0 * i as f64 + 1.0) * k as f64 * std::f64::consts::PI / (2.0 * n)).cos();
        }
    }
    let alpha = |u: usize| -> f64 {
        if u == 0 {
            (1.0 / n).sqrt()
        } else {
            (2.0 / n).sqrt()
        }
    };

    let mut rows = [0.0f64; PHASH_GRID * PHASH_GRID];
    for y in 0..PHASH_GRID {
        for u in 0..PHASH_GRID {
            let mut sum = 0.0;
            for x in 0..PHASH_GRID {
                sum += input[y * PHASH_GRID + x] * cos_table[u][x];
            }
            rows[y * PHASH_GRID + u] = alpha(u) * sum;
        }
    }

    let mut out = [0.0f64; PHASH_GRID * PHASH_GRID];
    for x in 0..PHASH_GRID {
        for v in 0..PHASH_GRID {
            let mut sum = 0.0;
            for y in 0..PHASH_GRID {
                sum += rows[y * PHASH_GRID + x] * cos_table[v][y];
            }
            out[v * PHASH_GRID + x] = alpha(v) * sum;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Xorshift64(u64);

    impl Xorshift64 {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    /// Opaque diagonal gradient with per-channel value `(x + y) * 255 / (w + h - 2)`.
    fn gradient_rgba(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let denom = width + height - 2;
        for y in 0..height {
            for x in 0..width {
                let v = ((x + y) * 255 / denom) as u8;
                let p = ((y * width + x) * 4) as usize;
                rgba[p] = v;
                rgba[p + 1] = v;
                rgba[p + 2] = v;
                rgba[p + 3] = 255;
            }
        }
        rgba
    }

    /// Exact `factor`×`factor` block-average downscale (requires divisibility).
    fn downsample_avg(src: &[u8], width: u32, height: u32, factor: u32) -> Vec<u8> {
        let nw = width / factor;
        let nh = height / factor;
        let mut out = vec![0u8; (nw * nh * 4) as usize];
        let area = factor * factor;
        for oy in 0..nh {
            for ox in 0..nw {
                let mut sum = [0u32; 4];
                for dy in 0..factor {
                    for dx in 0..factor {
                        let p = (((oy * factor + dy) * width + (ox * factor + dx)) * 4) as usize;
                        for c in 0..4 {
                            sum[c] += src[p + c] as u32;
                        }
                    }
                }
                let o = ((oy * nw + ox) * 4) as usize;
                for c in 0..4 {
                    out[o + c] = (sum[c] / area) as u8;
                }
            }
        }
        out
    }

    /// Grayscale checkerboard with squares of `cell` pixels.
    fn checkerboard_rgba(width: u32, height: u32, cell: u32) -> Vec<u8> {
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let on = (x / cell + y / cell).is_multiple_of(2);
                let v = if on { 220u8 } else { 30u8 };
                let p = ((y * width + x) * 4) as usize;
                rgba[p] = v;
                rgba[p + 1] = v;
                rgba[p + 2] = v;
                rgba[p + 3] = 255;
            }
        }
        rgba
    }

    /// Photo-like texture: box-blurred noise (17×17 window).
    fn blobs_rgba(width: u32, height: u32, seed: u64) -> Vec<u8> {
        let mut rng = Xorshift64(seed);
        let wh = (width * height) as usize;
        let base: Vec<u8> = (0..wh).map(|_| (rng.next() % 256) as u8).collect();
        let mut out = vec![0u8; wh];
        let r = 8i32;
        for y in 0..height as i32 {
            for x in 0..width as i32 {
                let mut s = 0i64;
                let mut c = 0i64;
                for dy in -r..=r {
                    for dx in -r..=r {
                        let yy = y + dy;
                        let xx = x + dx;
                        if yy >= 0 && yy < height as i32 && xx >= 0 && xx < width as i32 {
                            s += base[(yy * width as i32 + xx) as usize] as i64;
                            c += 1;
                        }
                    }
                }
                out[(y * width as i32 + x) as usize] = (s / c) as u8;
            }
        }
        let mut rgba = vec![0u8; wh * 4];
        for (i, &v) in out.iter().enumerate() {
            rgba[i * 4] = v;
            rgba[i * 4 + 1] = v;
            rgba[i * 4 + 2] = v;
            rgba[i * 4 + 3] = 255;
        }
        rgba
    }

    /// Add a brightness offset of +6 and per-pixel uniform noise in `[-3, 3]`.
    fn add_brightness_noise(rgba: &[u8], seed: u64) -> Vec<u8> {
        let mut rng = Xorshift64(seed);
        let mut out = rgba.to_vec();
        for px in out.as_chunks_mut::<4>().0 {
            let noise = (rng.next() % 7) as i32 - 3;
            for v in px[..3].iter_mut() {
                *v = (*v as i32 + 6 + noise).clamp(0, 255) as u8;
            }
        }
        out
    }

    /// Exact 2× nearest-neighbour enlargement.
    fn enlarge_nn(src: &[u8], width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0u8; ((width * 2) * (height * 2) * 4) as usize];
        for y in 0..height * 2 {
            for x in 0..width * 2 {
                let p = ((y / 2 * width + x / 2) * 4) as usize;
                let o = ((y * width * 2 + x) * 4) as usize;
                out[o..o + 4].copy_from_slice(&src[p..p + 4]);
            }
        }
        out
    }

    #[test]
    fn mih_finds_near_duplicates_and_supports_distance_4_and_remove() {
        let mut mih = MihIndex::default();
        let base = 0xAAAA_BBBB_CCCC_DDDDu64;
        mih.insert(ItemId(1), base);
        mih.insert(ItemId(2), base ^ 0x0001_0001_0001_0001); // 1 bit flipped in every band (dist 4)
        mih.insert(ItemId(3), 0x0000_0000_0000_0000);

        assert_eq!(mih.query_within(base, 3), vec![(ItemId(1), 0)]);
        assert_eq!(
            mih.query_within(base, 4),
            vec![(ItemId(1), 0), (ItemId(2), 4)]
        );
        assert!(mih.remove(ItemId(2)));
        assert_eq!(mih.query_within(base, 4), vec![(ItemId(1), 0)]);
    }

    #[test]
    fn mih_scales_to_many_items_and_removes_cleanly() {
        let mut mih = MihIndex::default();
        let mut rng = Xorshift64(0x9E37_79B9_7F4A_7C15);
        let count = 256usize;
        let mut base = [0u64; 256];
        for b in base.iter_mut() {
            *b = (rng.next() << 32) ^ rng.next();
        }
        for (i, &b) in base.iter().enumerate() {
            mih.insert(ItemId(i as u32), b);
            // Near copy: a single flipped bit (distance 1, exact band match).
            mih.insert(ItemId((i + count) as u32), b ^ 1);
        }
        assert_eq!(mih.hashes.len(), count * 2);

        for (i, &b) in base.iter().enumerate() {
            assert_eq!(
                mih.query_within(b, 1),
                vec![(ItemId(i as u32), 0), (ItemId((i + count) as u32), 1)]
            );
        }

        for i in 0..count {
            assert!(mih.remove(ItemId((i + count) as u32)));
        }
        assert!(!mih.remove(ItemId((count * 2) as u32))); // never inserted
        assert_eq!(mih.hashes.len(), count);
        for (i, &b) in base.iter().enumerate() {
            assert_eq!(mih.query_within(b, 2), vec![(ItemId(i as u32), 0)]);
        }
    }

    #[test]
    fn cluster_near_duplicates_finds_connected_components() {
        let mut mih = MihIndex::default();
        // Chain A(1) - B(2) - C(3): dist(A,B) = 1, dist(B,C) = 1, dist(A,C) = 2.
        mih.insert(ItemId(1), 0b000);
        mih.insert(ItemId(2), 0b001);
        mih.insert(ItemId(3), 0b011);
        // Pair D(4) - E(5): distance 1.
        let d = 0xFF00_0000_0000_0000;
        mih.insert(ItemId(4), d);
        mih.insert(ItemId(5), d ^ 0x0000_0000_0000_0001);
        // Lone F(6): far from everything.
        mih.insert(ItemId(6), 0x5555_5555_5555_5555);

        let groups = cluster_near_duplicates(&mih, 2);
        assert_eq!(
            groups,
            vec![
                DuplicateGroup {
                    representative: ItemId(1),
                    members: vec![(ItemId(2), 1), (ItemId(3), 2)],
                },
                DuplicateGroup {
                    representative: ItemId(4),
                    members: vec![(ItemId(5), 1)],
                },
            ]
        );

        // Wide threshold merges everything; members sorted by (distance, id) from the rep.
        let all = cluster_near_duplicates(&mih, 64);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].representative, ItemId(1));
        assert_eq!(
            all[0].members,
            vec![
                (ItemId(2), 1),
                (ItemId(3), 2),
                (ItemId(4), 8),
                (ItemId(5), 9),
                (ItemId(6), 32),
            ]
        );
    }

    #[test]
    fn cluster_near_duplicates_indexed_scale_and_distance_4_completeness() {
        let mut rng = Xorshift64(0xF00D_F00D_0000_0001);
        let count = 2048usize;
        let mut mih = MihIndex::default();
        let mut base = Vec::with_capacity(count);
        for i in 0..count {
            let h = (rng.next() << 32) ^ rng.next();
            mih.insert(ItemId(i as u32), h);
            base.push(h);
            // Exact distance-4 partner: one bit flipped in every band.
            mih.insert(ItemId((i + count) as u32), h ^ 0x0001_0001_0001_0001);
        }
        let groups = cluster_near_duplicates(&mih, 4);
        assert_eq!(groups.len(), count);
        for g in &groups {
            assert_eq!(g.members.len(), 1);
            assert_eq!(g.members[0].1, 4);
        }

        // Radius 0 with no duplicates must be empty (indexed path, no false positives).
        let mut lone = MihIndex::default();
        for (i, &h) in base.iter().enumerate() {
            lone.insert(ItemId(i as u32), h);
        }
        assert!(cluster_near_duplicates(&lone, 0).is_empty());
    }

    #[test]
    fn phash_resized_perturbed_stays_near_and_unrelated_is_far() {
        let (w, h) = (128u32, 128u32);
        let original = gradient_rgba(w, h);
        let h_original = compute_phash_rgba(&original, w, h).unwrap();

        // Downscale 128x128 -> 64x64 and add slight brightness + noise perturbation.
        let small = downsample_avg(&original, w, h, 2);
        let mut rng = Xorshift64(0x1234_5678_9ABC_DEF0);
        let mut perturbed = small.clone();
        for px in perturbed.as_chunks_mut::<4>().0 {
            let noise = (rng.next() % 7) as i32 - 3;
            for v in px[..3].iter_mut() {
                *v = (*v as i32 + 6 + noise).clamp(0, 255) as u8;
            }
        }
        let h_perturbed = compute_phash_rgba(&perturbed, 64, 64).unwrap();
        let near_dist = hamming_distance(h_original, h_perturbed);
        assert!(
            near_dist <= 4,
            "perturbed image {near_dist} bits away from original (> 4)"
        );

        // Unrelated: deterministic pseudo-random noise image.
        let mut noise_rgba = vec![0u8; (w * h * 4) as usize];
        for px in noise_rgba.as_chunks_mut::<4>().0 {
            let v = (rng.next() % 256) as u8;
            px[..3].fill(v);
            px[3] = 255;
        }
        let h_noise = compute_phash_rgba(&noise_rgba, w, h).unwrap();
        let far_dist = hamming_distance(h_original, h_noise);
        assert!(
            far_dist >= 12,
            "unrelated image {far_dist} bits away (< 12)"
        );
    }

    #[test]
    fn phash_pattern_and_textures_stay_stable_and_distinct() {
        let (w, h) = (128u32, 128u32);

        // Checkerboard pattern: resized + perturbed stays near.
        let cb = checkerboard_rgba(w, h, 8);
        let h_cb = compute_phash_rgba(&cb, w, h).unwrap();
        let cb_small = downsample_avg(&cb, w, h, 2);
        let h_cb_pert =
            compute_phash_rgba(&add_brightness_noise(&cb_small, 0x4242), 64, 64).unwrap();
        let d_cb = hamming_distance(h_cb, h_cb_pert);
        assert!(d_cb <= 4, "perturbed checkerboard {d_cb} bits away (> 4)");

        // Photo-like texture: resized + perturbed stays near, distinct textures differ.
        let blobs1 = blobs_rgba(w, h, 0xB10B_0001);
        let h_blobs1 = compute_phash_rgba(&blobs1, w, h).unwrap();
        let blobs_small = downsample_avg(&blobs1, w, h, 2);
        let h_blobs_pert =
            compute_phash_rgba(&add_brightness_noise(&blobs_small, 0xB10B_0002), 64, 64).unwrap();
        let d_blobs = hamming_distance(h_blobs1, h_blobs_pert);
        assert!(d_blobs <= 4, "perturbed texture {d_blobs} bits away (> 4)");

        let blobs2 = blobs_rgba(w, h, 0xB10B_0003);
        let h_blobs2 = compute_phash_rgba(&blobs2, w, h).unwrap();
        let d_tex = hamming_distance(h_blobs1, h_blobs2);
        assert!(d_tex >= 12, "unrelated textures {d_tex} bits away (< 12)");

        // Broadband textures must not saturate into near-identical hashes.
        let mut rng = Xorshift64(0x1234_5678_9ABC_DEF0);
        let mut noise1 = vec![0u8; (w * h * 4) as usize];
        for px in noise1.as_chunks_mut::<4>().0 {
            let v = (rng.next() % 256) as u8;
            px[..3].fill(v);
            px[3] = 255;
        }
        let h_noise1 = compute_phash_rgba(&noise1, w, h).unwrap();
        let mut noise2 = vec![0u8; (w * h * 4) as usize];
        let mut rng2 = Xorshift64(0xDEAD_BEEF_1234_5678);
        for px in noise2.as_chunks_mut::<4>().0 {
            let v = (rng2.next() % 256) as u8;
            px[..3].fill(v);
            px[3] = 255;
        }
        let h_noise2 = compute_phash_rgba(&noise2, w, h).unwrap();
        let d_noise = hamming_distance(h_noise1, h_noise2);
        assert!(d_noise >= 12, "unrelated noise {d_noise} bits away (< 12)");
        assert_ne!(h_noise1, h_noise2);

        // Inverting luminance flips the significant coefficients' sign bits, so the hash
        // must change (not collapse as a magnitude-only hash would).
        let negated: Vec<u8> = noise1
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [255 - px[0], 255 - px[1], 255 - px[2], px[3]])
            .collect();
        let d_neg = hamming_distance(h_noise1, compute_phash_rgba(&negated, w, h).unwrap());
        assert!(d_neg >= 12, "negated texture only {d_neg} bits away");
    }

    #[test]
    fn phash_undersized_axis_averages_independently() {
        // Odd width (31) with alternating uniform rows: the width axis is point-sampled but
        // the height axis must still average rows to gray, matching the 2x enlargement.
        let (w, h) = (31u32, 64u32);
        let mut stripes = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let v = if y % 2 == 0 { 255u8 } else { 0u8 };
            for x in 0..w {
                let p = ((y * w + x) * 4) as usize;
                stripes[p] = v;
                stripes[p + 1] = v;
                stripes[p + 2] = v;
                stripes[p + 3] = 255;
            }
        }
        let enlarged = enlarge_nn(&stripes, w, h);
        let a = compute_phash_rgba(&stripes, w, h).unwrap();
        let b = compute_phash_rgba(&enlarged, w * 2, h * 2).unwrap();
        assert_eq!(
            hamming_distance(a, b),
            0,
            "stripes hash {a:016x}, enlarged hash {b:016x}"
        );
    }

    #[test]
    fn phash_solid_colours_have_distinct_hashes() {
        let solid = |r: u8, g: u8, b: u8| {
            let mut px = vec![0u8; 32 * 32 * 4];
            for c in px.as_chunks_mut::<4>().0 {
                c[0] = r;
                c[1] = g;
                c[2] = b;
                c[3] = 255;
            }
            px
        };
        let black = compute_phash_rgba(&solid(0, 0, 0), 32, 32).unwrap();
        let white = compute_phash_rgba(&solid(255, 255, 255), 32, 32).unwrap();
        let red = compute_phash_rgba(&solid(255, 0, 0), 32, 32).unwrap();
        let mid = compute_phash_rgba(&solid(128, 128, 128), 32, 32).unwrap();
        assert_ne!(black, 0, "solid black must not collapse to hash zero");
        assert_ne!(white, 0);
        assert_ne!(black, white);
        assert_ne!(black, red);
        assert_ne!(white, mid);
        assert_eq!(compute_phash_rgba(&solid(0, 0, 0), 32, 32).unwrap(), black);
    }

    #[test]
    fn cluster_near_duplicates_groups_identical_hashes_efficiently() {
        let mut mih = MihIndex::default();
        let base = 0x1234_5678_9ABC_DEF0u64;
        for i in 0..512 {
            mih.insert(ItemId(i), base);
        }
        for (i, bit) in [1u64, 2, 4, 8].into_iter().enumerate() {
            mih.insert(ItemId(512 + i as u32), base ^ bit);
        }
        let groups = cluster_near_duplicates(&mih, 2);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].representative, ItemId(0));
        assert_eq!(groups[0].members.len(), 515);
        assert_eq!(groups[0].members[0], (ItemId(1), 0));
        assert_eq!(groups[0].members[510], (ItemId(511), 0));
        assert_eq!(groups[0].members[511], (ItemId(512), 1));
        assert_eq!(groups[0].members[514], (ItemId(515), 1));
    }

    #[test]
    fn phash_solid_luma_levels_stay_near() {
        // Two solids two luma units apart (121 vs 123) cross a quantization boundary;
        // the Gray-coded level keeps them within tolerance.
        let solid = |luma: u8| {
            let mut px = vec![0u8; 32 * 32 * 4];
            for c in px.as_chunks_mut::<4>().0 {
                c[0] = luma;
                c[1] = luma;
                c[2] = luma;
                c[3] = 255;
            }
            px
        };
        let a = compute_phash_rgba(&solid(121), 32, 32).unwrap();
        let b = compute_phash_rgba(&solid(123), 32, 32).unwrap();
        let d = hamming_distance(a, b);
        assert!(d <= 4, "luma 121 vs 123 is {d} bits away (> 4)");
        // Worst boundary in the old binary encoding was 2^m - 1 -> 2^m.
        let c = compute_phash_rgba(&solid(127), 32, 32).unwrap();
        let e = compute_phash_rgba(&solid(129), 32, 32).unwrap();
        let d2 = hamming_distance(c, e);
        assert!(d2 <= 4, "luma 127 vs 129 is {d2} bits away (> 4)");
        // Reviewer example: 165 -> level 41 / gray 61, 167 -> level 42 / gray 63.
        let f = compute_phash_rgba(&solid(165), 32, 32).unwrap();
        let g = compute_phash_rgba(&solid(167), 32, 32).unwrap();
        let d3 = hamming_distance(f, g);
        assert!(d3 <= 4, "luma 165 vs 167 is {d3} bits away (> 4)");
    }

    #[test]
    fn cluster_band_bucket_skew_is_bounded_and_complete() {
        // Photo-like hashes concentrate band 0: the eight strongest coefficients are all
        // significant, so only their 8 sign bits differ (256 distinct band-0 keys).
        let mut rng = Xorshift64(0xCAFE_0000_0000_0001);
        let n = 16_384usize;
        let mut mih = MihIndex::default();
        for i in 0..n {
            // The eight strongest coefficients are all significant, so the even bit
            // positions 0..14 are forced to 1 (0x5555). Their sign bits are the odd
            // positions 1..15: spread one random byte across them -> 256 distinct keys.
            let r = rng.next() % 256;
            let mut key0 = 0x5555u64;
            for j in 0..8 {
                if (r >> j) & 1 == 1 {
                    key0 |= 1 << (2 * j + 1);
                }
            }
            let hash = key0
                | ((rng.next() & 0xFFFF) << 16)
                | ((rng.next() & 0xFFFF) << 32)
                | ((rng.next() & 0xFFFF) << 48);
            mih.insert(ItemId(i as u32), hash);
        }
        // The predicted structure holds: exactly 256 band-0 keys, each with ~n/256 items
        // and none far above that mean, so the skew is bounded rather than unbounded.
        assert_eq!(mih.bands[0].len(), 256);
        let max_bucket = mih.bands[0].values().map(Vec::len).max().unwrap();
        assert!(
            max_bucket < 4 * n / 256,
            "band-0 bucket {max_bucket} >= 4 * n/256"
        );

        // Distance-1 partners (one bit flipped in band 0) must all be found despite skew.
        let mut embedded = 0;
        for i in 0..32u32 {
            let base = mih.hashes[&ItemId(i)];
            mih.insert(ItemId(n as u32 + i), base ^ 0x0000_0000_0000_0001);
            embedded += 1;
        }
        let groups = cluster_near_duplicates(&mih, 1);
        let pairs: Vec<&DuplicateGroup> = groups.iter().filter(|g| g.members.len() == 1).collect();
        assert!(
            pairs.len() >= embedded,
            "found {} of {embedded} embedded pairs under band-0 skew",
            pairs.len()
        );
    }

    #[test]
    fn phash_is_deterministic_and_validates_input() {
        let (w, h) = (64u32, 48u32);
        let rgba = gradient_rgba(w, h);
        let a = compute_phash_rgba(&rgba, w, h).unwrap();
        let b = compute_phash_rgba(&rgba, w, h).unwrap();
        assert_eq!(a, b);

        assert!(compute_phash_rgba(&[], 0, 0).is_err());
        assert!(compute_phash_rgba(&[0u8; 16], 2, 2).is_ok());
        assert!(compute_phash_rgba(&[0u8; 15], 2, 2).is_err());
    }

    #[test]
    fn phash_file_roundtrips_png_and_reports_decode_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (w, h) = (64u32, 48u32);
        let rgba = gradient_rgba(w, h);
        let img = image::RgbaImage::from_raw(w, h, rgba.clone()).unwrap();
        let path = dir.path().join("gradient.png");
        let mut file = std::fs::File::create(&path).unwrap();
        img.write_to(&mut file, image::ImageFormat::Png).unwrap();

        assert_eq!(
            compute_phash_file(&path).unwrap(),
            compute_phash_rgba(&rgba, w, h).unwrap()
        );
        assert!(compute_phash_file(&dir.path().join("missing.png")).is_err());
    }
}
