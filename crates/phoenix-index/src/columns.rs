//! Dense Structure-of-Arrays (SoA) column store indexed by dense `ItemId(u32)`.

use std::mem::size_of;

use phoenix_core::{ContentRating, Item, ItemId, MediaKind, clamp_rating};

/// Borrowed projection of the `items` columns stored in `ColumnStore` and `BitmapStore`.
///
/// Lets bulk hydrators stream SQLite rows directly into the index without allocating full
/// [`Item`] structs or unused text/blob fields (`eagle_id`, `url`, `annotation`, hashes, JSON).
#[derive(Debug, Clone, Copy)]
pub struct IndexedItemRef<'a> {
    pub id: ItemId,
    pub name: &'a str,
    pub ext: &'a str,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
    pub rating: u8,
    pub content_rating: ContentRating,
    pub favourite: bool,
    pub seen: bool,
    pub trashed: bool,
}

impl<'a> From<&'a Item> for IndexedItemRef<'a> {
    fn from(item: &'a Item) -> Self {
        Self {
            id: item.id,
            name: &item.name,
            ext: &item.ext,
            kind: item.kind,
            size_bytes: item.size_bytes,
            width: item.width,
            height: item.height,
            created_at_ms: item.created_at_ms,
            modified_at_ms: item.modified_at_ms,
            rating: item.rating,
            content_rating: item.content_rating,
            favourite: item.favourite,
            seen: item.seen,
            trashed: item.trashed_at_ms.is_some(),
        }
    }
}

#[derive(Debug, Default)]
pub struct ColumnStore {
    pub name_lower: Vec<String>,
    pub created_at_ms: Vec<i64>,
    pub modified_at_ms: Vec<i64>,
    pub size_bytes: Vec<u64>,
    pub width: Vec<u32>,
    pub height: Vec<u32>,
    pub rating: Vec<u8>,
    pub kind: Vec<MediaKind>,
    pub content_rating: Vec<ContentRating>,
    pub favourite: Vec<bool>,
    pub seen: Vec<bool>,
    pub trashed: Vec<bool>,
}

impl ColumnStore {
    pub fn len(&self) -> usize {
        self.created_at_ms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.created_at_ms.is_empty()
    }

    /// Allocates every column with `cap` capacity up front so dense growth toward the
    /// ~2M-item budget avoids repeated reallocation.
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            name_lower: Vec::with_capacity(cap),
            created_at_ms: Vec::with_capacity(cap),
            modified_at_ms: Vec::with_capacity(cap),
            size_bytes: Vec::with_capacity(cap),
            width: Vec::with_capacity(cap),
            height: Vec::with_capacity(cap),
            rating: Vec::with_capacity(cap),
            kind: Vec::with_capacity(cap),
            content_rating: Vec::with_capacity(cap),
            favourite: Vec::with_capacity(cap),
            seen: Vec::with_capacity(cap),
            trashed: Vec::with_capacity(cap),
        }
    }

    /// Grows every column in lockstep until slot `id` exists, filling the new rows with
    /// default values so dense indexing via `id.0 as usize` never panics.
    pub fn ensure_slot(&mut self, id: ItemId) {
        let target = id.0 as usize + 1;
        if target <= self.len() {
            return;
        }
        self.name_lower.resize(target, String::new());
        self.created_at_ms.resize(target, 0);
        self.modified_at_ms.resize(target, 0);
        self.size_bytes.resize(target, 0);
        self.width.resize(target, 0);
        self.height.resize(target, 0);
        self.rating.resize(target, 0);
        self.kind.resize(target, MediaKind::Other);
        self.content_rating.resize(target, ContentRating::Unrated);
        self.favourite.resize(target, false);
        self.seen.resize(target, false);
        self.trashed.resize(target, false);
        self.assert_lockstep();
    }

    /// Inserts or overwrites the row for `item.id`, storing `name.to_lowercase()` and
    /// clamping `rating` into `0..=5`.
    pub fn upsert_item(&mut self, item: &Item) {
        self.upsert_indexed(&IndexedItemRef::from(item));
    }

    /// Inserts or overwrites the row for `item.id` from a lean projection.
    pub fn upsert_indexed(&mut self, item: &IndexedItemRef<'_>) {
        self.ensure_slot(item.id);
        let i = item.id.0 as usize;
        self.name_lower[i] = item.name.to_lowercase();
        self.created_at_ms[i] = item.created_at_ms;
        self.modified_at_ms[i] = item.modified_at_ms;
        self.size_bytes[i] = item.size_bytes;
        self.width[i] = item.width;
        self.height[i] = item.height;
        self.rating[i] = clamp_rating(item.rating);
        self.kind[i] = item.kind;
        self.content_rating[i] = item.content_rating;
        self.favourite[i] = item.favourite;
        self.seen[i] = item.seen;
        self.trashed[i] = item.trashed;
        self.assert_lockstep();
    }

    pub fn mark_trashed(&mut self, id: ItemId, trashed: bool) {
        self.ensure_slot(id);
        self.trashed[id.0 as usize] = trashed;
        self.assert_lockstep();
    }

    pub fn set_rating(&mut self, id: ItemId, rating: u8) {
        self.ensure_slot(id);
        self.rating[id.0 as usize] = clamp_rating(rating);
        self.assert_lockstep();
    }

    pub fn set_favourite(&mut self, id: ItemId, favourite: bool) {
        self.ensure_slot(id);
        self.favourite[id.0 as usize] = favourite;
        self.assert_lockstep();
    }

    pub fn set_seen(&mut self, id: ItemId, seen: bool) {
        self.ensure_slot(id);
        self.seen[id.0 as usize] = seen;
        self.assert_lockstep();
    }

    pub fn set_content_rating(&mut self, id: ItemId, cr: ContentRating) {
        self.ensure_slot(id);
        self.content_rating[id.0 as usize] = cr;
        self.assert_lockstep();
    }

    pub fn rename(&mut self, id: ItemId, name: &str) {
        self.ensure_slot(id);
        self.name_lower[id.0 as usize] = name.to_lowercase();
        self.assert_lockstep();
    }

    /// Approximate heap footprint in bytes: each column's `Vec` allocation at its current
    /// `capacity`, plus the `String` buffers inside `name_lower`. Used for the
    /// ~160–240 MB budget at 2M items.
    pub fn estimated_heap_bytes(&self) -> usize {
        let columns = [
            self.name_lower
                .capacity()
                .saturating_mul(size_of::<String>()),
            self.created_at_ms
                .capacity()
                .saturating_mul(size_of::<i64>()),
            self.modified_at_ms
                .capacity()
                .saturating_mul(size_of::<i64>()),
            self.size_bytes.capacity().saturating_mul(size_of::<u64>()),
            self.width.capacity().saturating_mul(size_of::<u32>()),
            self.height.capacity().saturating_mul(size_of::<u32>()),
            self.rating.capacity().saturating_mul(size_of::<u8>()),
            self.kind.capacity().saturating_mul(size_of::<MediaKind>()),
            self.content_rating
                .capacity()
                .saturating_mul(size_of::<ContentRating>()),
            self.favourite.capacity().saturating_mul(size_of::<bool>()),
            self.seen.capacity().saturating_mul(size_of::<bool>()),
            self.trashed.capacity().saturating_mul(size_of::<bool>()),
        ];
        let name_buffers: usize = self.name_lower.iter().map(|s| s.capacity()).sum();
        columns
            .into_iter()
            .fold(name_buffers, usize::saturating_add)
    }

    /// Debug-only invariant: every column Vec holds exactly `len()` rows.
    fn assert_lockstep(&self) {
        debug_assert_eq!(self.len(), self.name_lower.len());
        debug_assert_eq!(self.len(), self.created_at_ms.len());
        debug_assert_eq!(self.len(), self.modified_at_ms.len());
        debug_assert_eq!(self.len(), self.size_bytes.len());
        debug_assert_eq!(self.len(), self.width.len());
        debug_assert_eq!(self.len(), self.height.len());
        debug_assert_eq!(self.len(), self.rating.len());
        debug_assert_eq!(self.len(), self.kind.len());
        debug_assert_eq!(self.len(), self.content_rating.len());
        debug_assert_eq!(self.len(), self.favourite.len());
        debug_assert_eq!(self.len(), self.seen.len());
        debug_assert_eq!(self.len(), self.trashed.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{EagleId, Item, MediaKind};

    fn sample_item(id: ItemId) -> Item {
        Item {
            id,
            eagle_id: EagleId(format!("SAMPLE{:08}", id.0)),
            name: format!("Photo {}", id.0),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 2048,
            width: 800,
            height: 600,
            duration_ms: None,
            created_at_ms: 1_700_000_000_000,
            modified_at_ms: 1_700_000_100_000,
            rating: 4,
            content_rating: ContentRating::Safe,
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

    fn all_lengths(store: &ColumnStore) -> [usize; 12] {
        [
            store.name_lower.len(),
            store.created_at_ms.len(),
            store.modified_at_ms.len(),
            store.size_bytes.len(),
            store.width.len(),
            store.height.len(),
            store.rating.len(),
            store.kind.len(),
            store.content_rating.len(),
            store.favourite.len(),
            store.seen.len(),
            store.trashed.len(),
        ]
    }

    #[test]
    fn sparse_upserts_keep_columns_lockstep() {
        let mut store = ColumnStore::with_capacity(8);
        assert!(store.is_empty());
        for id in [ItemId(0), ItemId(3), ItemId(50), ItemId(4096)] {
            store.upsert_item(&sample_item(id));
            store.mark_trashed(id, true);
            store.set_rating(id, 9);
            store.set_favourite(id, true);
            store.set_seen(id, true);
            store.set_content_rating(id, ContentRating::Explicit);
            store.rename(id, "MiXeD CaSe");
        }
        assert_eq!(store.len(), 4097);
        for &n in &all_lengths(&store) {
            assert_eq!(n, store.len());
        }
        // Slots between inserted IDs are default-filled, not uninitialized.
        assert_eq!(store.name_lower[1], "");
        assert_eq!(store.rating[1], 0);
        assert_eq!(store.kind[2], MediaKind::Other);
        assert_eq!(store.content_rating[2], ContentRating::Unrated);
        assert!(!store.trashed[1]);
        // Dense read-back of the last touched row.
        assert_eq!(store.name_lower[4096], "mixed case");
        assert_eq!(store.rating[4096], 5);
        assert!(store.trashed[4096]);
        assert!(store.favourite[4096]);
    }

    #[test]
    fn rating_is_clamped_on_upsert_and_set() {
        let mut store = ColumnStore::default();
        store.set_rating(ItemId(0), 7);
        assert_eq!(store.rating[0], 5);
        store.set_rating(ItemId(1), 0);
        assert_eq!(store.rating[1], 0);

        let mut item = sample_item(ItemId(2));
        item.rating = 200;
        store.upsert_item(&item);
        assert_eq!(store.rating[2], 5);
        assert_eq!(store.len(), 3);
    }

    #[test]
    fn rename_lowercases_with_unicode() {
        let mut store = ColumnStore::default();
        store.upsert_item(&sample_item(ItemId(0)));
        store.rename(ItemId(0), "CAFÉ Älbum");
        assert_eq!(store.name_lower[0], "café älbum");

        // ensure_slot on a fresh sparse id leaves every column filled.
        store.rename(ItemId(4), "NEW");
        assert_eq!(store.name_lower[4], "new");
        assert_eq!(store.len(), 5);
        assert!(all_lengths(&store).iter().all(|&n| n == 5));
    }

    #[test]
    fn estimated_heap_bytes_tracks_capacity_and_string_buffers() {
        let empty = ColumnStore::default();
        assert_eq!(empty.estimated_heap_bytes(), 0);

        // with_capacity allocates eagerly, so an empty store already occupies heap.
        let prealloc = ColumnStore::with_capacity(10_000);
        assert!(prealloc.estimated_heap_bytes() > 0);

        let mut store = ColumnStore::with_capacity(1);
        let mut last = store.estimated_heap_bytes();
        for i in 0..10_000u32 {
            store.upsert_item(&sample_item(ItemId(i)));
            assert!(store.estimated_heap_bytes() >= last);
            last = store.estimated_heap_bytes();
        }
        assert!(store.estimated_heap_bytes() > 0);

        // Raw per-row column storage is covered by the estimate.
        let row = size_of::<String>()
            + size_of::<i64>() * 2
            + size_of::<u64>()
            + size_of::<u32>() * 2
            + size_of::<u8>()
            + size_of::<MediaKind>()
            + size_of::<ContentRating>()
            + size_of::<bool>() * 3;
        assert!(store.estimated_heap_bytes() >= store.len() * row);
    }

    #[test]
    fn smoke_100k_upserts_stay_lockstep() {
        let mut store = ColumnStore::with_capacity(100_000);
        let mut item = sample_item(ItemId(0));
        for i in 0..100_000u32 {
            item.id = ItemId(i);
            item.name = format!("Photo {:05}", i);
            item.rating = (i % 8) as u8;
            item.trashed_at_ms = (i % 10 == 0).then_some(1_700_000_200_000);
            store.upsert_item(&item);
        }
        assert_eq!(store.len(), 100_000);
        for &n in &all_lengths(&store) {
            assert_eq!(n, 100_000);
        }
        // Ratings above 5 clamp; the rest pass through.
        assert_eq!(store.rating[0], 0);
        assert_eq!(store.rating[5], 5);
        assert_eq!(store.rating[6], 5);
        assert_eq!(store.rating[9], 1);
        for i in 0..100_000u32 {
            assert_eq!(store.name_lower[i as usize], format!("photo {:05}", i));
            assert_eq!(store.trashed[i as usize], i % 10 == 0);
        }
    }
}
