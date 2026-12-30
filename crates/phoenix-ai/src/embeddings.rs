//! SigLIP2 multimodal embeddings and exact in-memory cosine similarity index (D10, D11, D18).
//!
//! [`InMemoryEmbeddingIndex`] stores L2-normalized vectors in one flat `f32` buffer so cosine
//! similarity is a single dot product per candidate, maintains only a bounded top-k heap during
//! search (`O(k)` scratch memory), and streams compact binary persistence directly through
//! `BufWriter` / `BufReader` with an atomic temp-file + rename write.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use phoenix_core::atomic_fs::{self, WriteOptions};
use phoenix_core::{ItemId, PhoenixError, Result};

/// Streaming I/O buffer size used for embedding index save/load (256 KiB).
const IO_BUF_BYTES: usize = 256 * 1024;

/// File magic written ahead of every persisted index (`PHXEMBED`, 8 ASCII bytes).
const MAGIC: [u8; 8] = *b"PHXEMBED";

/// On-disk format revision; bumped whenever the layout below changes incompatibly.
const VERSION: u32 = 1;

/// `magic(8) + version(4) + dim(4) + count(8)`, all little-endian.
const HEADER_LEN: usize = 8 + 4 + 4 + 8;

/// Default upper bound on indexed items per library to keep in-memory f32 embedding storage
/// bounded (~300 MB for 768-dimensional f32 SigLIP2 vectors; switching to f16 in a future
/// revision would halve that footprint).
pub const MAX_EMBEDDING_ITEMS: usize = 100_000;

pub trait EmbeddingIndex: Send + Sync {
    fn dimension(&self) -> usize;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool;
    fn upsert(&mut self, item_id: ItemId, vector: &[f32]) -> Result<()>;
    /// Drops the stored vector for `item_id`; returns `false` when the item had none.
    fn remove(&mut self, item_id: ItemId) -> Result<bool>;
    fn search(&self, query: &[f32], top_k: usize) -> Result<Vec<(ItemId, f32)>>;
}

/// Exact in-memory cosine index over L2-normalized vectors.
///
/// Rows live in a single `vectors` buffer of `ids.len() * dim` floats, with `slots` mapping an
/// item to its row. `remove` fills a hole with the last row, so iteration order is not insertion
/// order; result order is always fully determined by score and then [`ItemId`].
#[derive(Debug)]
pub struct InMemoryEmbeddingIndex {
    dim: usize,
    ids: Vec<ItemId>,
    vectors: Vec<f32>,
    slots: HashMap<ItemId, usize>,
    max_items: Option<usize>,
}

impl InMemoryEmbeddingIndex {
    pub fn new(dim: usize) -> Self {
        Self {
            dim,
            ids: Vec::new(),
            vectors: Vec::new(),
            slots: HashMap::new(),
            max_items: None,
        }
    }

    /// Creates an index enforcing a hard upper bound on distinct indexed items (e.g.
    /// [`MAX_EMBEDDING_ITEMS`]) so memory usage remains bounded. Updating an already-indexed item
    /// in place is always permitted.
    pub fn with_max_items(dim: usize, max_items: usize) -> Self {
        Self {
            max_items: Some(max_items),
            ..Self::new(dim)
        }
    }

    pub fn max_items(&self) -> Option<usize> {
        self.max_items
    }

    pub fn set_max_items(&mut self, max_items: Option<usize>) {
        self.max_items = max_items;
    }

    pub fn is_at_capacity(&self) -> bool {
        self.max_items.is_some_and(|cap| self.ids.len() >= cap)
    }

    pub fn contains(&self, item_id: ItemId) -> bool {
        self.slots.contains_key(&item_id)
    }

    pub fn ids(&self) -> &[ItemId] {
        &self.ids
    }

    pub fn clear(&mut self) {
        self.ids.clear();
        self.vectors.clear();
        self.slots.clear();
    }

    /// Top-k cosine matches for `query`, considering only items for which `allow(id)` returns
    /// `true`. Filtering happens before top-k truncation so excluded items (trashed or locked)
    /// can never displace valid matches or leak into results.
    pub fn search_where(
        &self,
        query: &[f32],
        top_k: usize,
        allow: impl Fn(ItemId) -> bool,
    ) -> Result<Vec<(ItemId, f32)>> {
        self.validate(query)?;
        let mut normalized = Vec::with_capacity(self.dim);
        normalize_into(query, &mut normalized)?;
        if top_k == 0 || self.is_empty() {
            return Ok(Vec::new());
        }
        let scored = self
            .rows()
            .filter(|(id, _)| allow(*id))
            .map(|(id, vector)| (id, cosine(&normalized, vector)));
        Ok(select_top_k(scored, top_k))
    }

    /// Top-k cosine matches for an already-stored item, excluding the item itself and any item
    /// rejected by `allow`. Errors when `item_id` has no stored embedding.
    pub fn find_similar_to_item_where(
        &self,
        item_id: ItemId,
        top_k: usize,
        allow: impl Fn(ItemId) -> bool,
    ) -> Result<Vec<(ItemId, f32)>> {
        let slot = self.slots.get(&item_id).copied().ok_or_else(|| {
            PhoenixError::NotFound(format!("item {} has no embedding", item_id.0))
        })?;
        if top_k == 0 || self.ids.len() <= 1 {
            return Ok(Vec::new());
        }
        let query = self.row(slot);
        let scored = self
            .rows()
            .enumerate()
            .filter(|(row, (id, _))| *row != slot && allow(*id))
            .map(|(_, (id, vector))| (id, cosine(query, vector)));
        Ok(select_top_k(scored, top_k))
    }

    /// Top-k cosine matches for an already-stored item, excluding the item itself (D34
    /// inspector "Similar" strip). Errors when the item has no embedding.
    pub fn find_similar_to_item(
        &self,
        item_id: ItemId,
        top_k: usize,
    ) -> Result<Vec<(ItemId, f32)>> {
        self.find_similar_to_item_where(item_id, top_k, |_| true)
    }

    /// Persists the index as `magic | version | dim | count` followed by one
    /// `(u32 item_id, [f32; dim])` record per vector, all little-endian, streamed directly
    /// through a [`BufWriter`] so saving multi-GB indexes never doubles memory usage.
    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        let dim = u32::try_from(self.dim).map_err(|_| {
            PhoenixError::InvalidInput(format!(
                "embedding dimension {} does not fit in u32",
                self.dim
            ))
        })?;
        let count = u64::try_from(self.ids.len()).map_err(|_| {
            PhoenixError::InvalidInput("embedding count does not fit in u64".into())
        })?;
        let record = 4usize
            .checked_add(
                self.dim
                    .checked_mul(4)
                    .ok_or_else(|| PhoenixError::InvalidInput("embedding size overflow".into()))?,
            )
            .ok_or_else(|| PhoenixError::InvalidInput("embedding size overflow".into()))?;
        let _total =
            HEADER_LEN
                .checked_add(record.checked_mul(self.ids.len()).ok_or_else(|| {
                    PhoenixError::InvalidInput("embedding file size overflow".into())
                })?)
                .ok_or_else(|| PhoenixError::InvalidInput("embedding file size overflow".into()))?;

        atomic_fs::write_with(path, WriteOptions::FILE_SYNCED.create_parent(), |file| {
            let mut writer = BufWriter::with_capacity(IO_BUF_BYTES, file);
            writer.write_all(&MAGIC)?;
            writer.write_all(&VERSION.to_le_bytes())?;
            writer.write_all(&dim.to_le_bytes())?;
            writer.write_all(&count.to_le_bytes())?;
            for (id, vector) in self.rows() {
                writer.write_all(&id.0.to_le_bytes())?;
                for &value in vector {
                    writer.write_all(&value.to_le_bytes())?;
                }
            }
            writer.flush()
        })?;
        Ok(())
    }

    /// Reads an index written by [`Self::save_to_file`], streaming records through a
    /// [`BufReader`] to avoid loading a duplicate copy of the file into RAM. Rejects truncated,
    /// foreign, or non-finite payloads and re-normalizes every vector on the way in.
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let total_len = file.metadata()?.len();
        let reader = BufReader::with_capacity(IO_BUF_BYTES, file);
        Self::from_reader(reader, total_len)
    }

    fn from_reader<R: Read>(mut reader: R, total_len: u64) -> Result<Self> {
        let mut header = [0u8; HEADER_LEN];
        read_exact_checked(&mut reader, &mut header)?;
        if header[0..8] != MAGIC {
            return Err(PhoenixError::InvalidInput(
                "not a phoenix embedding index (bad magic)".into(),
            ));
        }
        let version = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
        if version != VERSION {
            return Err(PhoenixError::Unsupported(format!(
                "embedding index version {version} is not supported (expected {VERSION})"
            )));
        }
        let dim = u32::from_le_bytes([header[12], header[13], header[14], header[15]]) as usize;
        if dim == 0 {
            return Err(PhoenixError::InvalidInput(
                "embedding index declares dimension 0".into(),
            ));
        }
        let count_u64 = u64::from_le_bytes([
            header[16], header[17], header[18], header[19], header[20], header[21], header[22],
            header[23],
        ]);
        let count = usize::try_from(count_u64)
            .map_err(|_| PhoenixError::InvalidInput("embedding count is too large".into()))?;
        let record = 4usize
            .checked_add(dim.checked_mul(4).ok_or_else(|| {
                PhoenixError::InvalidInput("embedding dimension is too large".into())
            })?)
            .ok_or_else(|| PhoenixError::InvalidInput("embedding dimension is too large".into()))?;
        let file_overflow = || PhoenixError::InvalidInput("embedding file size overflow".into());
        let expected = (HEADER_LEN as u64)
            .checked_add(
                (record as u64)
                    .checked_mul(count_u64)
                    .ok_or_else(file_overflow)?,
            )
            .ok_or_else(file_overflow)?;
        if total_len != expected {
            return Err(PhoenixError::InvalidInput(format!(
                "embedding index length mismatch: expected {expected} bytes, found {total_len}"
            )));
        }

        let mut index = Self::new(dim);
        index.ids.reserve(count);
        index.vectors.reserve(count.saturating_mul(dim));
        index.slots.reserve(count);

        let mut record_buf = vec![0u8; record];
        let mut vector = vec![0.0f32; dim];
        for _ in 0..count {
            read_exact_checked(&mut reader, &mut record_buf)?;
            let item_id = ItemId(u32::from_le_bytes([
                record_buf[0],
                record_buf[1],
                record_buf[2],
                record_buf[3],
            ]));
            if index.slots.contains_key(&item_id) {
                return Err(PhoenixError::InvalidInput(format!(
                    "embedding index contains duplicate item {}",
                    item_id.0
                )));
            }
            for (dst, chunk) in vector.iter_mut().zip(record_buf[4..].as_chunks::<4>().0) {
                *dst = f32::from_bits(u32::from_le_bytes(*chunk));
            }
            let row = index.ids.len();
            normalize_into(&vector, &mut index.vectors)?;
            index.ids.push(item_id);
            index.slots.insert(item_id, row);
        }
        Ok(index)
    }

    fn row(&self, slot: usize) -> &[f32] {
        let start = slot * self.dim;
        &self.vectors[start..start + self.dim]
    }

    fn rows(&self) -> impl Iterator<Item = (ItemId, &[f32])> {
        let dim = self.dim;
        self.ids
            .iter()
            .enumerate()
            .map(move |(slot, &id)| (id, &self.vectors[slot * dim..(slot + 1) * dim]))
    }

    fn validate(&self, vector: &[f32]) -> Result<()> {
        if vector.len() != self.dim {
            return Err(PhoenixError::InvalidInput(format!(
                "embedding dimension mismatch: expected {}, got {}",
                self.dim,
                vector.len()
            )));
        }
        if vector.iter().any(|value| !value.is_finite()) {
            return Err(PhoenixError::InvalidInput(
                "embedding vector contains non-finite values".into(),
            ));
        }
        Ok(())
    }
}

impl EmbeddingIndex for InMemoryEmbeddingIndex {
    fn dimension(&self) -> usize {
        self.dim
    }

    fn len(&self) -> usize {
        self.ids.len()
    }

    fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    fn upsert(&mut self, item_id: ItemId, vector: &[f32]) -> Result<()> {
        self.validate(vector)?;
        let mut normalized = Vec::with_capacity(self.dim);
        normalize_into(vector, &mut normalized)?;
        match self.slots.get(&item_id).copied() {
            Some(slot) => {
                let start = slot * self.dim;
                self.vectors[start..start + self.dim].copy_from_slice(&normalized);
            }
            None => {
                if let Some(cap) = self.max_items
                    && self.ids.len() >= cap
                {
                    return Err(PhoenixError::InvalidInput(format!(
                        "embedding index capacity reached ({cap} items)"
                    )));
                }
                let slot = self.ids.len();
                self.ids.push(item_id);
                self.vectors.extend_from_slice(&normalized);
                self.slots.insert(item_id, slot);
            }
        }
        Ok(())
    }

    fn remove(&mut self, item_id: ItemId) -> Result<bool> {
        let Some(slot) = self.slots.remove(&item_id) else {
            return Ok(false);
        };
        let last = self.ids.len() - 1;
        self.ids.swap_remove(slot);
        if slot != last {
            let (dst, src) = (slot * self.dim, last * self.dim);
            self.vectors.copy_within(src..src + self.dim, dst);
            self.slots.insert(self.ids[slot], slot);
        }
        self.vectors.truncate(last * self.dim);
        Ok(true)
    }

    fn search(&self, query: &[f32], top_k: usize) -> Result<Vec<(ItemId, f32)>> {
        self.search_where(query, top_k, |_| true)
    }
}

fn read_exact_checked<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<()> {
    reader.read_exact(buf).map_err(|err| {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            PhoenixError::InvalidInput("embedding index is truncated".into())
        } else {
            PhoenixError::Io(err)
        }
    })
}

fn normalize_into(vector: &[f32], out: &mut Vec<f32>) -> Result<()> {
    let mut norm_sq = 0.0f64;
    for &value in vector {
        if !value.is_finite() {
            return Err(PhoenixError::InvalidInput(
                "embedding vector contains non-finite values".into(),
            ));
        }
        norm_sq += f64::from(value) * f64::from(value);
    }
    if !norm_sq.is_finite() || norm_sq <= 0.0 {
        return Err(PhoenixError::InvalidInput(
            "embedding vector has zero L2 norm".into(),
        ));
    }
    let inv = 1.0 / norm_sq.sqrt();
    out.extend(vector.iter().map(|&value| (f64::from(value) * inv) as f32));
    Ok(())
}

/// Dot product of two unit vectors, clamped so accumulated rounding cannot report a cosine
/// outside `[-1, 1]`.
fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let mut sum = 0.0f64;
    for (&x, &y) in a.iter().zip(b) {
        sum += f64::from(x) * f64::from(y);
    }
    (sum as f32).clamp(-1.0, 1.0)
}

/// Heap entry ordered so the *worst* retained candidate (lowest score, or highest [`ItemId`] on
/// tie) sits at the top of a max-heap, letting [`select_top_k`] evict it in `O(log k)`.
#[derive(Debug, Clone, Copy)]
struct TopKEntry {
    id: ItemId,
    score: f32,
}

impl PartialEq for TopKEntry {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.score.to_bits() == other.score.to_bits()
    }
}

impl Eq for TopKEntry {}

impl Ord for TopKEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse of `compare_ranked` so `BinaryHeap::peek()` returns the worst kept match.
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.id.cmp(&other.id))
    }
}

impl PartialOrd for TopKEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Keeps the `top_k` highest scores in a bounded heap (`O(k)` memory), ordering ties by
/// ascending [`ItemId`] so repeated queries over an unchanged index always return the same
/// sequence.
fn select_top_k(scored: impl Iterator<Item = (ItemId, f32)>, top_k: usize) -> Vec<(ItemId, f32)> {
    if top_k == 0 {
        return Vec::new();
    }
    let mut heap: BinaryHeap<TopKEntry> = BinaryHeap::with_capacity(top_k.min(1024));
    for (id, score) in scored {
        let entry = TopKEntry { id, score };
        if heap.len() < top_k {
            heap.push(entry);
        } else if let Some(mut worst) = heap.peek_mut()
            && entry < *worst
        {
            *worst = entry;
        }
    }
    let mut ranked: Vec<(ItemId, f32)> = heap.into_iter().map(|e| (e.id, e.score)).collect();
    ranked.sort_unstable_by(compare_ranked);
    ranked
}

fn compare_ranked(a: &(ItemId, f32), b: &(ItemId, f32)) -> Ordering {
    b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant};

    use tempfile::tempdir;

    use super::*;

    struct Xorshift64(u64);

    impl Xorshift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn next_f32(&mut self) -> f32 {
            let unit = (self.next_u64() >> 40) as f32 / 16_777_216.0;
            unit * 2.0 - 1.0
        }
    }

    fn random_vector(rng: &mut Xorshift64, dim: usize) -> Vec<f32> {
        (0..dim).map(|_| rng.next_f32()).collect()
    }

    fn expect_invalid<T: std::fmt::Debug>(result: Result<T>) {
        match result {
            Err(PhoenixError::InvalidInput(_)) => {}
            other => panic!("expected InvalidInput, got {other:?}"),
        }
    }

    fn reference_cosine(a: &[f32], b: &[f32]) -> f64 {
        let dot: f64 = a
            .iter()
            .zip(b)
            .map(|(&x, &y)| f64::from(x) * f64::from(y))
            .sum();
        let norm_a = a
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            .sqrt();
        let norm_b = b
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            .sqrt();
        dot / (norm_a * norm_b)
    }

    fn patch_u32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn saved_bytes(index: &InMemoryEmbeddingIndex) -> Vec<u8> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("index.bin");
        index.save_to_file(&path).unwrap();
        fs::read(&path).unwrap()
    }

    #[test]
    fn dimension_and_quality_validation_rejects_bad_vectors() {
        let mut index = InMemoryEmbeddingIndex::new(4);
        assert_eq!(index.dimension(), 4);
        assert!(index.is_empty());
        assert_eq!(index.len(), 0);

        expect_invalid(index.upsert(ItemId(1), &[1.0, 0.0, 0.0]));
        expect_invalid(index.upsert(ItemId(1), &[f32::NAN, 0.0, 0.0, 1.0]));
        expect_invalid(index.upsert(ItemId(1), &[f32::INFINITY, 0.0, 0.0, 1.0]));
        expect_invalid(index.upsert(ItemId(1), &[0.0, 0.0, 0.0, 0.0]));
        expect_invalid(index.upsert(ItemId(1), &[0.0, -0.0, 0.0, 0.0]));
        assert_eq!(index.len(), 0);

        expect_invalid(index.search(&[1.0, 0.0, 0.0], 5));
        expect_invalid(index.search(&[f32::NAN, 0.0, 0.0, 0.0], 5));
        expect_invalid(index.search(&[0.0, 0.0, 0.0, 0.0], 5));

        index.upsert(ItemId(1), &[1.0, 2.0, 3.0, 4.0]).unwrap();
        assert_eq!(index.len(), 1);
        assert!(!index.is_empty());
    }

    #[test]
    fn upsert_replaces_existing_item_in_place() {
        let mut index = InMemoryEmbeddingIndex::new(2);
        index.upsert(ItemId(7), &[1.0, 0.0]).unwrap();
        index.upsert(ItemId(7), &[0.0, 1.0]).unwrap();
        assert_eq!(index.len(), 1);

        let hits = index.search(&[0.0, 1.0], 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, ItemId(7));
        assert!((hits[0].1 - 1.0).abs() < 1e-6);
        assert_eq!(index.find_similar_to_item(ItemId(7), 5).unwrap(), vec![]);
    }

    #[test]
    fn search_ranks_by_exact_cosine() {
        let mut index = InMemoryEmbeddingIndex::new(3);
        index.upsert(ItemId(1), &[1.0, 0.0, 0.0]).unwrap();
        index.upsert(ItemId(2), &[3.0, 4.0, 0.0]).unwrap();
        index.upsert(ItemId(3), &[0.0, 1.0, 0.0]).unwrap();
        index.upsert(ItemId(4), &[-1.0, 0.0, 0.0]).unwrap();

        let hits = index.search(&[2.0, 0.0, 0.0], 3).unwrap();
        assert_eq!(
            hits.iter().map(|(id, _)| id.0).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!((hits[0].1 - 1.0).abs() < 1e-6);
        assert!((hits[1].1 - 0.6).abs() < 1e-6);
        assert!(hits[2].1.abs() < 1e-6);

        let all = index.search(&[1.0, 0.0, 0.0], 99).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[3].0, ItemId(4));
        assert!((all[3].1 + 1.0).abs() < 1e-6);
    }

    #[test]
    fn search_ties_break_on_lowest_item_id() {
        let mut index = InMemoryEmbeddingIndex::new(2);
        for id in [9u32, 3, 41] {
            index.upsert(ItemId(id), &[1.0, 0.0]).unwrap();
        }
        let hits = index.search(&[1.0, 0.0], 3).unwrap();
        assert_eq!(
            hits.iter().map(|(id, _)| id.0).collect::<Vec<_>>(),
            vec![3, 9, 41]
        );
        // Deterministic across repeated queries.
        assert_eq!(index.search(&[1.0, 0.0], 3).unwrap(), hits);
    }

    #[test]
    fn search_handles_zero_and_oversized_top_k() {
        let mut index = InMemoryEmbeddingIndex::new(2);
        assert_eq!(index.search(&[1.0, 0.0], 5).unwrap(), vec![]);
        index.upsert(ItemId(1), &[1.0, 0.0]).unwrap();
        assert_eq!(index.search(&[1.0, 0.0], 0).unwrap(), vec![]);
        assert_eq!(index.search(&[1.0, 0.0], 1_000).unwrap().len(), 1);
    }

    #[test]
    fn find_similar_to_item_excludes_self_and_orders_scores() {
        let mut index = InMemoryEmbeddingIndex::new(2);
        index.upsert(ItemId(10), &[1.0, 0.0]).unwrap();
        index.upsert(ItemId(11), &[0.0, 1.0]).unwrap();
        index.upsert(ItemId(12), &[-1.0, 0.0]).unwrap();

        let similar = index.find_similar_to_item(ItemId(10), 5).unwrap();
        assert_eq!(
            similar.iter().map(|(id, _)| id.0).collect::<Vec<_>>(),
            vec![11, 12]
        );
        assert!(similar[0].1.abs() < 1e-6);
        assert!((similar[1].1 + 1.0).abs() < 1e-6);
        assert!(!similar.iter().any(|(id, _)| *id == ItemId(10)));

        assert_eq!(index.find_similar_to_item(ItemId(10), 1).unwrap().len(), 1);
        assert_eq!(index.find_similar_to_item(ItemId(10), 0).unwrap(), vec![]);
        match index.find_similar_to_item(ItemId(999), 3) {
            Err(PhoenixError::NotFound(_)) => {}
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn remove_drops_vector_and_patches_swap_hole() {
        let mut index = InMemoryEmbeddingIndex::new(2);
        for id in 0..4u32 {
            index
                .upsert(ItemId(id), &[1.0, f32::from(id as u16)])
                .unwrap();
        }
        assert_eq!(index.len(), 4);

        assert!(index.remove(ItemId(1)).unwrap());
        assert!(!index.remove(ItemId(1)).unwrap());
        assert!(!index.remove(ItemId(404)).unwrap());
        assert_eq!(index.len(), 3);
        assert!(index.find_similar_to_item(ItemId(1), 1).is_err());

        let hits = index.search(&[1.0, 3.0], 3).unwrap();
        assert_eq!(
            hits.iter().map(|(id, _)| id.0).collect::<Vec<_>>(),
            vec![3, 2, 0]
        );
        assert!((hits[0].1 - 1.0).abs() < 1e-6);

        assert!(index.remove(ItemId(0)).unwrap());
        assert!(index.remove(ItemId(2)).unwrap());
        assert!(index.remove(ItemId(3)).unwrap());
        assert!(index.is_empty());
        assert_eq!(index.search(&[1.0, 0.0], 3).unwrap(), vec![]);
    }

    #[test]
    fn save_load_round_trips_exactly() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("embeddings.bin");
        let mut rng = Xorshift64(0x5eed_1234_abcd_9876);
        let mut index = InMemoryEmbeddingIndex::new(32);
        for id in 0..200u32 {
            index
                .upsert(ItemId(id), &random_vector(&mut rng, 32))
                .unwrap();
        }
        index.remove(ItemId(17)).unwrap();
        index
            .upsert(ItemId(4), &random_vector(&mut rng, 32))
            .unwrap();

        index.save_to_file(&path).unwrap();
        let expected_len = HEADER_LEN + index.len() * (4 + 32 * 4);
        assert_eq!(fs::read(&path).unwrap().len(), expected_len);

        let loaded = InMemoryEmbeddingIndex::load_from_file(&path).unwrap();
        assert_eq!(loaded.dimension(), index.dimension());
        assert_eq!(loaded.len(), index.len());
        assert_eq!(loaded.is_empty(), index.is_empty());

        let mut query_rng = Xorshift64(0x0bad_f00d_dead_beef);
        let query = random_vector(&mut query_rng, 32);
        let original = index.search(&query, 5).unwrap();
        let restored = loaded.search(&query, 5).unwrap();
        assert_eq!(
            original.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            restored.iter().map(|(id, _)| *id).collect::<Vec<_>>()
        );
        for ((_, before), (_, after)) in original.iter().zip(&restored) {
            assert!((before - after).abs() < 1e-6, "{before} vs {after}");
        }
        assert_eq!(
            index.find_similar_to_item(ItemId(9), 4).unwrap(),
            loaded
                .find_similar_to_item(ItemId(9), 4)
                .unwrap()
                .iter()
                .map(|(id, score)| (*id, *score))
                .collect::<Vec<_>>()
        );

        // Re-saving a loaded index produces byte-identical output.
        assert_eq!(saved_bytes(&loaded), fs::read(&path).unwrap());
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp_files() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("embeddings.bin");
        let mut index = InMemoryEmbeddingIndex::new(3);
        index.upsert(ItemId(1), &[1.0, 2.0, 3.0]).unwrap();
        index.save_to_file(&path).unwrap();
        let first = fs::read(&path).unwrap();
        index.upsert(ItemId(2), &[3.0, 2.0, 1.0]).unwrap();
        index.save_to_file(&path).unwrap();

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("embeddings.bin")]);
        assert_ne!(first, fs::read(&path).unwrap());
    }

    #[test]
    fn load_rejects_corrupt_or_foreign_files() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bad.bin");
        let mut index = InMemoryEmbeddingIndex::new(3);
        index.upsert(ItemId(1), &[1.0, 2.0, 3.0]).unwrap();
        let good = saved_bytes(&index);

        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        fs::write(&path, &bad_magic).unwrap();
        expect_invalid(InMemoryEmbeddingIndex::load_from_file(&path));

        let mut bad_version = good.clone();
        patch_u32(&mut bad_version, 8, VERSION + 1);
        fs::write(&path, &bad_version).unwrap();
        match InMemoryEmbeddingIndex::load_from_file(&path) {
            Err(PhoenixError::Unsupported(_)) => {}
            other => panic!("expected Unsupported, got {other:?}"),
        }

        let mut zero_dim = good.clone();
        patch_u32(&mut zero_dim, 12, 0);
        fs::write(&path, &zero_dim).unwrap();
        expect_invalid(InMemoryEmbeddingIndex::load_from_file(&path));

        let mut nan_value = good.clone();
        patch_u32(&mut nan_value, HEADER_LEN + 4, f32::NAN.to_bits());
        fs::write(&path, &nan_value).unwrap();
        expect_invalid(InMemoryEmbeddingIndex::load_from_file(&path));

        let mut zero_vector = good.clone();
        for offset in 0..3 {
            patch_u32(
                &mut zero_vector,
                HEADER_LEN + 4 + offset * 4,
                0.0f32.to_bits(),
            );
        }
        fs::write(&path, &zero_vector).unwrap();
        expect_invalid(InMemoryEmbeddingIndex::load_from_file(&path));

        let mut truncated = good.clone();
        truncated.truncate(good.len() - 4);
        fs::write(&path, &truncated).unwrap();
        expect_invalid(InMemoryEmbeddingIndex::load_from_file(&path));

        let mut trailing = good.clone();
        trailing.push(0);
        fs::write(&path, &trailing).unwrap();
        expect_invalid(InMemoryEmbeddingIndex::load_from_file(&path));

        let record = &good[HEADER_LEN..];
        let mut duplicate = good[..HEADER_LEN].to_vec();
        duplicate.extend_from_slice(record);
        duplicate.extend_from_slice(record);
        patch_u32(&mut duplicate, 16, 2);
        fs::write(&path, &duplicate).unwrap();
        expect_invalid(InMemoryEmbeddingIndex::load_from_file(&path));

        match InMemoryEmbeddingIndex::load_from_file(&dir.path().join("missing.bin")) {
            Err(PhoenixError::Io(_)) => {}
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn trait_object_supports_full_api() {
        let mut index: Box<dyn EmbeddingIndex> = Box::new(InMemoryEmbeddingIndex::new(2));
        index.upsert(ItemId(1), &[1.0, 0.0]).unwrap();
        index.upsert(ItemId(2), &[0.0, 1.0]).unwrap();
        assert_eq!(index.dimension(), 2);
        assert_eq!(index.len(), 2);
        assert!(!index.is_empty());
        assert_eq!(index.search(&[0.0, 1.0], 1).unwrap()[0].0, ItemId(2));
        assert!(index.remove(ItemId(1)).unwrap());
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn search_five_thousand_vectors_is_accurate_and_fast() {
        const COUNT: u32 = 5_000;
        const DIM: usize = 64;
        const TOP_K: usize = 10;

        let mut rng = Xorshift64(0x1234_5678_9abc_def1);
        let vectors: Vec<Vec<f32>> = (0..COUNT).map(|_| random_vector(&mut rng, DIM)).collect();
        let mut index = InMemoryEmbeddingIndex::new(DIM);
        for (position, vector) in vectors.iter().enumerate() {
            index.upsert(ItemId(position as u32), vector).unwrap();
        }
        assert_eq!(index.len(), COUNT as usize);

        let planted = 4_321usize;
        let mut query = vectors[planted].clone();
        query[0] += 0.01;
        query[7] -= 0.02;

        let mut reference: Vec<(u32, f64)> = vectors
            .iter()
            .enumerate()
            .map(|(position, vector)| (position as u32, reference_cosine(&query, vector)))
            .collect();
        reference.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let started = Instant::now();
        let hits = index.search(&query, TOP_K).unwrap();
        let elapsed = started.elapsed();

        assert_eq!(hits.len(), TOP_K);
        assert_eq!(hits[0].0, ItemId(planted as u32));
        assert!((hits[0].1 - 1.0).abs() < 1e-4);
        for (position, (id, score)) in hits.iter().enumerate() {
            assert_eq!(*id, ItemId(reference[position].0));
            let expected = reference[position].1;
            assert!(
                (f64::from(*score) - expected).abs() < 1e-5,
                "rank {position}: {score} vs {expected}"
            );
        }
        assert!(
            elapsed < Duration::from_millis(500),
            "5,000-vector search took {elapsed:?}"
        );
    }

    #[test]
    fn capacity_cap_and_filtered_search_helpers_work() {
        let mut index = InMemoryEmbeddingIndex::with_max_items(2, 2);
        assert_eq!(index.max_items(), Some(2));
        assert!(!index.is_at_capacity());
        index.upsert(ItemId(1), &[1.0, 0.0]).unwrap();
        index.upsert(ItemId(2), &[0.8, 0.6]).unwrap();
        assert!(index.is_at_capacity());
        assert!(index.contains(ItemId(1)));
        assert!(!index.contains(ItemId(3)));
        assert_eq!(index.ids().len(), 2);

        // Updating an existing item in place succeeds even at capacity.
        index.upsert(ItemId(2), &[0.0, 1.0]).unwrap();
        // Inserting a brand-new item past the cap is rejected.
        expect_invalid(index.upsert(ItemId(3), &[1.0, 1.0]));
        assert_eq!(index.len(), 2);

        // Filtered search excludes blocked items before top-k truncation.
        let hits = index
            .search_where(&[1.0, 0.0], 1, |id| id != ItemId(1))
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, ItemId(2));

        let similar = index
            .find_similar_to_item_where(ItemId(1), 5, |id| id != ItemId(2))
            .unwrap();
        assert!(similar.is_empty());

        // Removing frees a slot; clearing empties the index.
        assert!(index.remove(ItemId(1)).unwrap());
        assert!(!index.is_at_capacity());
        index.upsert(ItemId(3), &[1.0, 1.0]).unwrap();
        assert_eq!(index.len(), 2);
        index.clear();
        assert!(index.is_empty());
        assert!(!index.contains(ItemId(2)));
        assert!(!index.is_at_capacity());
    }
}
