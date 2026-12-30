//! Top-level `LibraryIndex` coordinator combining `ColumnStore`, `BitmapStore`, and
//! `PresortedOrders`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::mem::size_of;

use phoenix_core::{
    ChangeOp, Filter, Folder, FolderId, Item, ItemId, PhoenixError, Query, Result, TagAssignment,
    TagId, TagPredicate, clamp_rating, normalize_ext,
};
use rayon::prelude::*;
use roaring::RoaringBitmap;

use crate::bitmaps::BitmapStore;
use crate::columns::{ColumnStore, IndexedItemRef};
use crate::snapshot::QuerySnapshot;
use crate::sort::PresortedOrders;

/// Epoch a freshly built or empty index starts at; every mutation bumps it so open
/// `QuerySnapshot`s can tell that they are stale.
pub const INITIAL_EPOCH: u64 = 1;

/// Sparse metadata and relation patch for one existing item in [`LibraryIndex::patch_metadata_batch`].
#[derive(Debug, Clone, Copy)]
pub struct ItemMetadataPatch<'a> {
    pub id: ItemId,
    pub modified_at_ms: i64,
    pub name: Option<&'a str>,
    pub rating: Option<u8>,
    pub favourite: Option<bool>,
    pub seen: Option<bool>,
    pub trashed: Option<bool>,
    pub tags: Option<(&'a [TagAssignment], &'a [TagAssignment])>,
    pub folders: Option<(&'a [FolderId], &'a [FolderId])>,
}

#[derive(Debug)]
pub struct LibraryIndex {
    pub epoch: u64,
    pub columns: ColumnStore,
    pub bitmaps: BitmapStore,
    pub orders: PresortedOrders,
}

impl Default for LibraryIndex {
    fn default() -> Self {
        Self {
            epoch: INITIAL_EPOCH,
            columns: ColumnStore::default(),
            bitmaps: BitmapStore::default(),
            orders: PresortedOrders::default(),
        }
    }
}

/// Folder hierarchy as `id -> parent_id`, used to resolve recursive membership incrementally.
type ParentMap = HashMap<FolderId, FolderId>;

fn parent_map(folders: &[Folder]) -> ParentMap {
    folders
        .iter()
        .filter_map(|folder| folder.parent_id.map(|parent| (folder.id, parent)))
        .collect()
}

/// `folder_id` followed by every ancestor reachable through `parents`, cycle-guarded so a
/// malformed parent loop cannot spin.
fn ancestor_chain(folder_id: FolderId, parents: &ParentMap) -> Vec<FolderId> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(folder_id);
    while let Some(folder) = current {
        if !seen.insert(folder) {
            break;
        }
        chain.push(folder);
        current = parents.get(&folder).copied();
    }
    chain
}

/// Whether `folder` is `ancestor` itself or sits anywhere below it.
fn is_self_or_descendant(folder: FolderId, ancestor: FolderId, parents: &ParentMap) -> bool {
    let mut seen = HashSet::new();
    let mut current = Some(folder);
    while let Some(candidate) = current {
        if candidate == ancestor {
            return true;
        }
        if !seen.insert(candidate) {
            return false;
        }
        current = parents.get(&candidate).copied();
    }
    false
}

/// Mirrors the `sort.rs` tie-break: descending by column value, `ItemId` ascending on ties.
fn desc_value_order<T: Ord>(values: &[T], a: u32, b: u32) -> Ordering {
    values
        .get(b as usize)
        .cmp(&values.get(a as usize))
        .then_with(|| a.cmp(&b))
}

/// Mirrors the `sort.rs` tie-break: ascending by normalized name, `ItemId` ascending on ties.
fn name_order(names: &[String], a: u32, b: u32) -> Ordering {
    names
        .get(a as usize)
        .map(String::as_str)
        .unwrap_or("")
        .cmp(names.get(b as usize).map(String::as_str).unwrap_or(""))
        .then_with(|| a.cmp(&b))
}

/// Drops `id` from a permutation if it is already there, then inserts it at its sorted
/// position so the permutation stays a total order over the indexed ids.
///
/// The old entry is found by identity, not by `cmp`: callers update the columns first, so the
/// stored position of `id` no longer agrees with the comparator and a binary search could miss
/// it and duplicate the id. Every other entry keeps its key, so the remaining slice is still
/// ordered by `cmp` and the insertion point can be bisected.
fn resort_id(order: &mut Vec<u32>, id: u32, cmp: impl Fn(u32, u32) -> Ordering) {
    if let Some(existing) = order.iter().position(|&candidate| candidate == id) {
        order.remove(existing);
    }
    let at = match order.binary_search_by(|&probe| cmp(probe, id)) {
        Ok(at) | Err(at) => at,
    };
    order.insert(at, id);
}

/// A single metadata edit still has its old key. Locate it before overwriting
/// the column, then move only the intervening IDs. Both sides stay sorted.
fn replace_ordered_key<T>(
    order: &mut Vec<u32>,
    values: &mut [T],
    id: u32,
    value: T,
    cmp: impl Fn(&[T], u32, u32) -> Ordering,
) {
    let old = order.binary_search_by(|&other| cmp(values, other, id));
    values[id as usize] = value;
    let before = |&other: &u32| cmp(values, other, id).is_lt();
    if let Ok(at) = old {
        let left = order[..at].partition_point(before);
        if left < at {
            order[left..=at].rotate_right(1);
        } else {
            let shift = order[at + 1..].partition_point(before);
            order[at..=at + shift].rotate_left(1);
        }
    } else {
        order.insert(order.partition_point(before), id);
    }
}

/// For a small batch in a dense library, compact with a byte per ID and
/// merge runs backwards. Bisecting each run avoids comparing every name
/// in the library. Bound scratch space by the order length for sparse IDs.
fn resort_rewrites(
    order: &mut Vec<u32>,
    touched: &RoaringBitmap,
    cmp: impl Fn(u32, u32) -> Ordering,
) {
    let count = touched.len() as usize;
    let max_id = touched.max().unwrap_or_default() as usize;
    if count <= 1
        || count.saturating_mul(16) >= order.len()
        || max_id >= order.len().saturating_mul(2)
    {
        return resort_ids(order, touched, cmp);
    }
    let mut moved: Vec<_> = touched.iter().collect();
    let mut mask = vec![false; max_id + 1];
    for &id in &moved {
        mask[id as usize] = true;
    }
    order.retain(|&id| !mask.get(id as usize).copied().unwrap_or(false));
    moved.sort_unstable_by(|&a, &b| cmp(a, b));

    let mut kept = order.len();
    order.resize(kept + count, 0);
    // The untouched prefix ends at kept. Leave offset slots for earlier edits.
    for (offset, id) in moved.into_iter().enumerate().rev() {
        let at = order[..kept].partition_point(|&other| cmp(other, id).is_lt());
        order.copy_within(at..kept, at + offset + 1);
        order[at + offset] = id;
        kept = at;
    }
}

/// Re-files every id in `touched` after their sort keys changed, in `O(N + K log K)`: the
/// touched ids are pulled out in one pass, sorted, and merged back in place. Like
/// [`resort_id`], a touched id that was not in `order` is inserted. One id takes the
/// [`resort_id`] path.
fn resort_ids(order: &mut Vec<u32>, touched: &RoaringBitmap, cmp: impl Fn(u32, u32) -> Ordering) {
    match touched.len() {
        0 => return,
        1 => {
            if let Some(id) = touched.min() {
                resort_id(order, id, cmp);
            }
            return;
        }
        _ => {}
    }
    let mut moved = Vec::with_capacity(touched.len() as usize);
    order.retain(|&id| {
        if touched.contains(id) {
            moved.push(id);
            false
        } else {
            true
        }
    });
    if moved.len() < touched.len() as usize {
        let present: RoaringBitmap = moved.iter().copied().collect();
        moved.extend(touched.iter().filter(|id| !present.contains(*id)));
    }
    moved.sort_unstable_by(|&a, &b| cmp(a, b));

    let kept = order.len();
    order.resize(kept + moved.len(), 0);
    let (mut i, mut j, mut write) = (kept, moved.len(), order.len());
    while i > 0 && j > 0 {
        write -= 1;
        if cmp(order[i - 1], moved[j - 1]) == Ordering::Greater {
            order[write] = order[i - 1];
            i -= 1;
        } else {
            order[write] = moved[j - 1];
            j -= 1;
        }
    }
    order[..j].copy_from_slice(&moved[..j]);
}

/// Merges `touched` ids whose timestamps in `values` changed back into `order` in place in
/// `O(N + K log K)` time without reallocating `order`.
///
/// Compacts untouched elements to `order[0..kept]` while collecting the touched elements that
/// actually belong to `order`, sorts those `K` moved elements under `desc_value_order`, and
/// performs a backward two-pointer merge directly into `order[0..order.len()]`.
fn merge_modified_order(order: &mut [u32], values: &[i64], touched: &RoaringBitmap) {
    let n = order.len();
    let mut moved = Vec::with_capacity(touched.len() as usize);
    let mut kept = 0usize;
    for read in 0..n {
        let id = order[read];
        if touched.contains(id) {
            moved.push(id);
        } else {
            order[kept] = id;
            kept += 1;
        }
    }
    if moved.is_empty() {
        return;
    }
    moved.sort_unstable_by(|&a, &b| desc_value_order(values, a, b));

    let mut i = kept;
    let mut j = moved.len();
    let mut write = n;
    while i > 0 && j > 0 {
        write -= 1;
        let a = order[i - 1];
        let b = moved[j - 1];
        if desc_value_order(values, a, b) == Ordering::Greater {
            order[write] = a;
            i -= 1;
        } else {
            order[write] = b;
            j -= 1;
        }
    }
    if j > 0 {
        order[..j].copy_from_slice(&moved[..j]);
    }
}

/// Ids that belong in the permutations: everything an `include_trashed` query can match.
fn orderable_ids(bitmaps: &BitmapStore) -> RoaringBitmap {
    let mut ids = bitmaps.all_active.clone();
    ids |= &bitmaps.trashed;
    ids
}

/// Heap footprint of the five global permutations plus the per-folder manual orders.
fn permutations_heap_bytes(orders: &PresortedOrders) -> usize {
    let permutations = [
        &orders.by_created_desc,
        &orders.by_modified_desc,
        &orders.by_size_desc,
        &orders.by_rating_desc,
        &orders.by_name_asc,
    ];
    let mut total = permutations
        .iter()
        .map(|permutation| permutation.capacity().saturating_mul(size_of::<u32>()))
        .fold(0usize, usize::saturating_add);
    total = total.saturating_add(
        orders
            .by_folder_manual
            .len()
            .saturating_mul(size_of::<FolderId>() + size_of::<Vec<u32>>()),
    );
    for manual in orders.by_folder_manual.values() {
        total = total.saturating_add(manual.capacity().saturating_mul(size_of::<u32>()));
    }
    total
}

/// Streaming builder for [`LibraryIndex`] that writes lean item projections and relation rows
/// directly into [`ColumnStore`] and [`BitmapStore`] without materializing `Vec<Item>` or
/// intermediate per-item relation maps.
#[derive(Debug, Default)]
pub struct LibraryIndexBuilder {
    columns: ColumnStore,
    bitmaps: BitmapStore,
    item_count: usize,
    /// Set when a caller takes `&mut RoaringBitmap` via [`Self::tag_bitmap_mut`] for confirmed
    /// tags, so [`Self::finish`] rebuilds `bitmaps.tagged` from `by_tag`.
    tagged_dirty: bool,
}

impl LibraryIndexBuilder {
    pub fn with_capacity(item_capacity: usize) -> Self {
        Self {
            columns: ColumnStore::with_capacity(item_capacity),
            bitmaps: BitmapStore::default(),
            item_count: 0,
            tagged_dirty: false,
        }
    }

    /// Inserts one item's column values and item-table bitmaps during a streaming bulk build.
    ///
    /// Precondition: every `item.id` passed to `push_item` must be distinct. Pushing the same
    /// id twice skips the bitmap-removal pass (leaving stale bitmap entries from the earlier
    /// values) and increments [`Self::item_count`] again.
    pub fn push_item(&mut self, item: &IndexedItemRef<'_>) {
        self.columns.upsert_indexed(item);
        self.bitmaps.insert_item_fields(item);
        self.item_count += 1;
    }

    pub fn folder_bitmap_mut(&mut self, folder_id: FolderId) -> &mut RoaringBitmap {
        self.bitmaps.by_folder_direct.entry(folder_id).or_default()
    }

    /// Inserts or merges a pre-built direct-membership bitmap for `folder_id`, avoiding
    /// per-row map lookups when scanning `item_folders` grouped by folder.
    pub fn merge_folder_direct(&mut self, folder_id: FolderId, bitmap: RoaringBitmap) {
        if bitmap.is_empty() {
            return;
        }
        match self.bitmaps.by_folder_direct.entry(folder_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(bitmap);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                *entry.get_mut() |= &bitmap;
            }
        }
    }

    pub fn tag_bitmap_mut(&mut self, tag_id: TagId, suggested: bool) -> &mut RoaringBitmap {
        let map = if suggested {
            &mut self.bitmaps.by_suggested_tag
        } else {
            self.tagged_dirty = true;
            &mut self.bitmaps.by_tag
        };
        map.entry(tag_id).or_default()
    }

    /// Inserts or merges a pre-built bitmap for `(tag_id, suggested)`, avoiding per-row map
    /// lookups when scanning `item_tags` via `idx_item_tags_tag`.
    pub fn merge_tag_bitmap(&mut self, tag_id: TagId, suggested: bool, bitmap: RoaringBitmap) {
        if bitmap.is_empty() {
            return;
        }
        if !suggested && !self.tagged_dirty {
            self.bitmaps.tagged |= &bitmap;
        }
        let map = if suggested {
            &mut self.bitmaps.by_suggested_tag
        } else {
            &mut self.bitmaps.by_tag
        };
        match map.entry(tag_id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(bitmap);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                *entry.get_mut() |= &bitmap;
            }
        }
    }

    pub fn push_dominant_oklab_bin(&mut self, item_id: ItemId, oklab_bin: u8) {
        self.bitmaps
            .by_oklab_bin
            .entry(oklab_bin)
            .or_default()
            .insert(item_id.0);
    }

    pub fn item_count(&self) -> usize {
        self.item_count
    }

    /// Computes recursive folder and tag unions and the five presorted permutations, returning
    /// the finished index at [`INITIAL_EPOCH`].
    pub fn finish(self, folder_links: &[(FolderId, Option<FolderId>)]) -> LibraryIndex {
        self.finish_with_tags(folder_links, &[])
    }

    /// Computes recursive folder and tag unions from explicit parent links and builds the five
    /// presorted permutations, returning the finished index at [`INITIAL_EPOCH`].
    pub fn finish_with_tags(
        mut self,
        folder_links: &[(FolderId, Option<FolderId>)],
        tag_links: &[(TagId, Option<TagId>)],
    ) -> LibraryIndex {
        if self.tagged_dirty {
            self.bitmaps.rebuild_tagged();
        }
        self.bitmaps.rebuild_recursive_folder_links(folder_links);
        self.bitmaps.rebuild_recursive_tag_links(tag_links);
        let mut orders = PresortedOrders::default();
        orders.rebuild_from_columns(&self.columns, &orderable_ids(&self.bitmaps));
        LibraryIndex {
            epoch: INITIAL_EPOCH,
            columns: self.columns,
            bitmaps: self.bitmaps,
            orders,
        }
    }
}

impl LibraryIndex {
    /// Bulk-builds a full index from a library snapshot: dense columns, every inverted bitmap
    /// (including recursive folder unions derived once from `folders`), and the five presorted
    /// permutations. The result starts at [`INITIAL_EPOCH`].
    pub fn build_from_items(items: &[Item], folders: &[Folder]) -> Self {
        Self::build_from_items_with_tags(items, folders, &[])
    }

    /// Like [`Self::build_from_items`], also folding parent-child tag links into
    /// `bitmaps.by_tag_recursive`.
    pub fn build_from_items_with_tags(
        items: &[Item],
        folders: &[Folder],
        tags: &[phoenix_core::Tag],
    ) -> Self {
        let mut columns = ColumnStore::with_capacity(items.len());
        let mut bitmaps = BitmapStore::default();
        for item in items {
            columns.upsert_item(item);
        }
        for item in items {
            bitmaps.insert_item(item);
        }
        // Recursive membership is derived from the hierarchies in one pass instead of walking
        // every item's ancestor chains.
        bitmaps.rebuild_recursive_folders(folders);
        bitmaps.rebuild_recursive_tags(tags);

        let mut orders = PresortedOrders::default();
        orders.rebuild_from_columns(&columns, &orderable_ids(&bitmaps));

        Self {
            epoch: INITIAL_EPOCH,
            columns,
            bitmaps,
            orders,
        }
    }

    /// Recomputes `bitmaps.by_tag_recursive` after a tag hierarchy change and bumps `epoch`.
    pub fn rebuild_recursive_tags(&mut self, tags: &[phoenix_core::Tag]) {
        self.bitmaps.rebuild_recursive_tags(tags);
        self.epoch += 1;
    }

    /// Link-only variant of [`Self::rebuild_recursive_tags`].
    pub fn rebuild_recursive_tag_links(&mut self, tag_links: &[(TagId, Option<TagId>)]) {
        self.bitmaps.rebuild_recursive_tag_links(tag_links);
        self.epoch += 1;
    }

    /// Incrementally records newly created tag parent links without rebuilding all tag bitmaps.
    pub fn insert_tag_links(&mut self, links: &[(TagId, Option<TagId>)]) {
        for &(id, parent) in links {
            self.bitmaps.insert_tag_link(id, parent);
        }
        self.epoch += 1;
    }

    /// Incrementally updates `by_tag_recursive` along changed ancestor chains for committed tag
    /// reparents (falling back to a full rebuild only if a corrupt parent cycle is detected).
    pub fn reparent_tags(&mut self, changes: &[(TagId, Option<TagId>)]) {
        for &(id, parent) in changes {
            self.bitmaps.reparent_tag(id, parent);
        }
        self.epoch += 1;
    }

    /// Inserts or updates one item across the columns, every inverted bitmap, and the presorted
    /// permutations, then bumps `epoch`.
    ///
    /// Keeping the permutations sorted costs `O(N)` per call (a single memmove per permutation),
    /// which is right for live edits but not for hydrating a whole library — bulk callers use
    /// [`LibraryIndex::build_from_items`] or finish with [`LibraryIndex::rebuild_orders`].
    pub fn upsert_item(&mut self, item: &Item) {
        self.columns.upsert_item(item);
        self.bitmaps.upsert_item(item);
        self.resort_item(item.id);
        self.sync_all_manual_orders(item.id);
        self.epoch += 1;
    }

    /// Publish metadata edits with unchanged folder memberships, swatches and
    /// media properties. Visiting all tag and folder bitmaps would make a single
    /// tap depend on the size of the entire library's vocabulary.
    pub fn update_metadata(&mut self, item: &Item, previous_tags: &[TagAssignment]) {
        let id = item.id.0;
        if !self.bitmaps.all_active.contains(id) && !self.bitmaps.trashed.contains(id) {
            self.upsert_item(item);
            return;
        }
        self.patch_metadata(item, previous_tags, false);
        self.update_modified(&[(item.id, item.modified_at_ms)]);
        self.epoch += 1;
    }

    /// Patch an existing row. Batches defer sorting until all keys are final.
    /// Returns whether the normalized name and rating changed.
    fn patch_metadata(
        &mut self,
        item: &Item,
        previous_tags: &[TagAssignment],
        defer_sort: bool,
    ) -> (bool, bool) {
        let id = item.id;
        let at = id.0 as usize;
        if item.tags != previous_tags {
            self.bitmaps
                .replace_item_tags(id, previous_tags, &item.tags);
        }
        let lower = item.name.to_lowercase();
        let renamed = self.columns.name_lower[at] != lower;
        if renamed {
            if defer_sort {
                self.columns.name_lower[at] = lower;
            } else {
                replace_ordered_key(
                    &mut self.orders.by_name_asc,
                    &mut self.columns.name_lower,
                    id.0,
                    lower,
                    name_order,
                );
            }
        }
        let rating = clamp_rating(item.rating);
        let rerated = self.columns.rating[at] != rating;
        if rerated {
            if defer_sort {
                self.columns.set_rating(id, rating);
            } else {
                replace_ordered_key(
                    &mut self.orders.by_rating_desc,
                    &mut self.columns.rating,
                    id.0,
                    rating,
                    desc_value_order,
                );
            }
            self.bitmaps.set_rating(id, rating);
        }
        self.columns.set_favourite(id, item.favourite);
        self.bitmaps.set_favourite(id, item.favourite);
        self.columns.set_seen(id, item.seen);
        self.bitmaps.set_seen(id, item.seen);
        self.columns.mark_trashed(id, item.trashed_at_ms.is_some());
        self.bitmaps.set_trashed(id, item.trashed_at_ms.is_some());
        (renamed, rerated)
    }

    /// Publish committed rewrites in request order. Previous tags identify metadata-only
    /// edits. Only the global permutations can wait until the final value of each id:
    /// later patches depend on earlier tags, and rejoining a folder appends to its order.
    pub fn rewrite_items(&mut self, items: &[(&Item, Option<&[TagAssignment]>)]) {
        match items {
            [] => return,
            [(item, Some(previous))] => return self.update_metadata(item, previous),
            [(item, None)] => return self.upsert_item(item),
            _ => {}
        }
        let mut names = RoaringBitmap::new();
        let mut ratings = RoaringBitmap::new();
        let mut modified = RoaringBitmap::new();
        let mut created = RoaringBitmap::new();
        let mut sizes = RoaringBitmap::new();
        for &(item, previous) in items {
            let id = item.id.0;
            let at = id as usize;
            let known = self.bitmaps.all_active.contains(id) || self.bitmaps.trashed.contains(id);
            if !known || self.columns.modified_at_ms[at] != item.modified_at_ms {
                modified.insert(id);
            }
            let (renamed, rerated) = if let Some(tags) = previous
                && known
            {
                self.columns.modified_at_ms[at] = item.modified_at_ms;
                self.patch_metadata(item, tags, true)
            } else {
                if !known || self.columns.created_at_ms[at] != item.created_at_ms {
                    created.insert(id);
                }
                if !known || self.columns.size_bytes[at] != item.size_bytes {
                    sizes.insert(id);
                }
                let renamed = !known || self.columns.name_lower[at] != item.name.to_lowercase();
                let rerated = !known || self.columns.rating[at] != clamp_rating(item.rating);
                self.columns.upsert_item(item);
                self.bitmaps.upsert_item(item);
                self.sync_all_manual_orders(item.id);
                (renamed, rerated)
            };
            if renamed {
                names.insert(id);
            }
            if rerated {
                ratings.insert(id);
            }
        }
        let columns = &self.columns;
        let orders = &mut self.orders;
        resort_rewrites(&mut orders.by_name_asc, &names, |a, b| {
            name_order(&columns.name_lower, a, b)
        });
        resort_rewrites(&mut orders.by_rating_desc, &ratings, |a, b| {
            desc_value_order(&columns.rating, a, b)
        });
        resort_rewrites(&mut orders.by_modified_desc, &modified, |a, b| {
            desc_value_order(&columns.modified_at_ms, a, b)
        });
        resort_rewrites(&mut orders.by_created_desc, &created, |a, b| {
            desc_value_order(&columns.created_at_ms, a, b)
        });
        resort_rewrites(&mut orders.by_size_desc, &sizes, |a, b| {
            desc_value_order(&columns.size_bytes, a, b)
        });
        self.epoch += 1;
    }

    /// Applies sparse metadata and relation patches for a committed batch without hydrating full
    /// [`Item`] rows or touching unchanged bitmaps/permutations. Returns any ids not yet present
    /// in the index so the caller can upsert them from storage.
    pub fn patch_metadata_batch(&mut self, patches: &[ItemMetadataPatch<'_>]) -> Vec<ItemId> {
        if patches.is_empty() {
            return Vec::new();
        }
        let mut unknown = Vec::new();
        let mut names = RoaringBitmap::new();
        let mut ratings = RoaringBitmap::new();
        let mut modified = RoaringBitmap::new();
        for patch in patches {
            let id = patch.id.0;
            let at = id as usize;
            if !self.bitmaps.all_active.contains(id) && !self.bitmaps.trashed.contains(id) {
                unknown.push(patch.id);
                continue;
            }
            if self.columns.modified_at_ms[at] != patch.modified_at_ms {
                self.columns.modified_at_ms[at] = patch.modified_at_ms;
                modified.insert(id);
            }
            if let Some(name) = patch.name {
                let lower = name.to_lowercase();
                if self.columns.name_lower[at] != lower {
                    self.columns.name_lower[at] = lower;
                    names.insert(id);
                }
            }
            if let Some(rating) = patch.rating {
                let rating = clamp_rating(rating);
                if self.columns.rating[at] != rating {
                    self.columns.set_rating(patch.id, rating);
                    self.bitmaps.set_rating(patch.id, rating);
                    ratings.insert(id);
                }
            }
            if let Some(favourite) = patch.favourite {
                self.columns.set_favourite(patch.id, favourite);
                self.bitmaps.set_favourite(patch.id, favourite);
            }
            if let Some(seen) = patch.seen {
                self.columns.set_seen(patch.id, seen);
                self.bitmaps.set_seen(patch.id, seen);
            }
            if let Some(trashed) = patch.trashed {
                self.columns.mark_trashed(patch.id, trashed);
                self.bitmaps.set_trashed(patch.id, trashed);
            }
            if let Some((previous, current)) = patch.tags
                && previous != current
            {
                self.bitmaps.replace_item_tags(patch.id, previous, current);
            }
            if let Some((previous, current)) = patch.folders
                && previous != current
            {
                self.bitmaps
                    .replace_item_folders(patch.id, previous, current);
                self.sync_all_manual_orders(patch.id);
            }
        }
        let columns = &self.columns;
        let orders = &mut self.orders;
        if !names.is_empty() {
            resort_rewrites(&mut orders.by_name_asc, &names, |a, b| {
                name_order(&columns.name_lower, a, b)
            });
        }
        if !ratings.is_empty() {
            resort_rewrites(&mut orders.by_rating_desc, &ratings, |a, b| {
                desc_value_order(&columns.rating, a, b)
            });
        }
        if !modified.is_empty() {
            resort_rewrites(&mut orders.by_modified_desc, &modified, |a, b| {
                desc_value_order(&columns.modified_at_ms, a, b)
            });
        }
        self.epoch += 1;
        unknown
    }

    /// Saves the manual order for `folder_id`, appending every current member that
    /// `ordered_ids` omits so manual ordering can never hide items in the folder. Bumps `epoch`
    /// because the order a query materializes changes.
    pub fn set_folder_manual_order(&mut self, folder_id: FolderId, ordered_ids: Vec<u32>) {
        self.orders.set_folder_manual_order(folder_id, ordered_ids);
        let known: HashSet<u32> = self
            .orders
            .by_folder_manual
            .get(&folder_id)
            .map(|order| order.iter().copied().collect())
            .unwrap_or_default();
        let members: Vec<u32> = self
            .bitmaps
            .by_folder_recursive
            .get(&folder_id)
            .map(|members| members.iter().collect())
            .unwrap_or_default();
        if let Some(order) = self.orders.by_folder_manual.get_mut(&folder_id) {
            for id in members {
                if !known.contains(&id) {
                    order.push(id);
                }
            }
        }
        self.epoch += 1;
    }

    /// Rebuilds the five permutations from the columns, replacing per-item maintenance after a
    /// bulk run of [`LibraryIndex::upsert_item`] calls. Does not bump `epoch`.
    pub fn rebuild_orders(&mut self) {
        self.orders
            .rebuild_from_columns(&self.columns, &orderable_ids(&self.bitmaps));
    }

    /// Applies one `ChangeOp` incrementally and bumps `epoch`.
    ///
    /// `folders` supplies the folder hierarchy, so folder moves keep the recursive
    /// (`include_subfolders`) bitmaps exact without rebuilding them.
    pub fn apply_change_op(&mut self, op: &ChangeOp, folders: &[Folder]) {
        self.apply_change_ops(std::slice::from_ref(op), folders);
    }

    /// Applies a change-set's ops in order and bumps `epoch` once per op. The result is the
    /// same as calling [`LibraryIndex::apply_change_op`] for each op, but the work that used
    /// to repeat per op runs once per batch:
    ///
    /// - rating and name permutations re-file every touched id in one `O(N + K log K)` merge
    ///   instead of an `O(N)` scan and shift per op;
    /// - the folder hierarchy is read once, and items leaving a folder have their direct
    ///   folders looked up once (one pass over the folders) rather than once per op;
    /// - `tagged` is reconciled once, with one subtraction per tag bitmap, instead of probing
    ///   every tag bitmap for each item that lost a confirmed tag.
    pub fn apply_change_ops(&mut self, ops: &[ChangeOp], folders: &[Folder]) {
        if ops.is_empty() {
            return;
        }
        let has_folder_ops = ops.iter().any(|op| {
            matches!(
                op,
                ChangeOp::AddToFolder { .. } | ChangeOp::RemoveFromFolder { .. }
            )
        });
        let parents = if has_folder_ops {
            parent_map(folders)
        } else {
            ParentMap::new()
        };
        // Direct folders of every item that leaves a folder in this batch, kept current as the
        // ops run, so a removal knows the item's remaining folders without a full scan.
        let leaving: RoaringBitmap = ops
            .iter()
            .filter_map(|op| match op {
                ChangeOp::RemoveFromFolder { item_id, .. } => Some(item_id.0),
                _ => None,
            })
            .collect();
        let mut direct_folders: HashMap<u32, HashSet<FolderId>> = HashMap::new();
        if !leaving.is_empty() {
            for (&folder, bucket) in &self.bitmaps.by_folder_direct {
                for id in bucket & &leaving {
                    direct_folders.entry(id).or_default().insert(folder);
                }
            }
        }

        let mut maybe_untagged = RoaringBitmap::new();
        let mut rating_touched = RoaringBitmap::new();
        let mut name_touched = RoaringBitmap::new();
        for op in ops {
            let id = op.item_id();
            match op {
                ChangeOp::AddTag {
                    tag_id, suggested, ..
                } => self
                    .bitmaps
                    .add_tag_deferred(id, *tag_id, *suggested, &mut maybe_untagged),
                ChangeOp::RemoveTag { tag_id, .. } => {
                    self.bitmaps
                        .remove_tag_deferred(id, *tag_id, &mut maybe_untagged);
                }
                ChangeOp::AcceptSuggestedTag { tag_id, .. } => {
                    self.bitmaps.accept_suggested_tag(id, *tag_id);
                }
                ChangeOp::AddToFolder { folder_id, .. } => {
                    if leaving.contains(id.0) {
                        direct_folders.entry(id.0).or_default().insert(*folder_id);
                    }
                    self.add_to_folder(id, *folder_id, &parents);
                }
                ChangeOp::RemoveFromFolder { folder_id, .. } => {
                    let remaining = direct_folders.entry(id.0).or_default();
                    remaining.remove(folder_id);
                    let remaining: Vec<FolderId> = remaining.iter().copied().collect();
                    self.remove_from_folder(id, *folder_id, &remaining, &parents);
                }
                ChangeOp::SetRating { rating, .. } => {
                    self.columns.set_rating(id, *rating);
                    self.bitmaps.set_rating(id, *rating);
                    rating_touched.insert(id.0);
                }
                ChangeOp::SetContentRating { rating, .. } => {
                    let previous = self.columns.content_rating.get(id.0 as usize).copied();
                    self.columns.set_content_rating(id, *rating);
                    if let Some(previous) = previous
                        && let Some(bucket) = self.bitmaps.by_content_rating.get_mut(&previous)
                    {
                        bucket.remove(id.0);
                    }
                    self.bitmaps
                        .by_content_rating
                        .entry(*rating)
                        .or_default()
                        .insert(id.0);
                }
                ChangeOp::SetFavourite { favourite, .. } => {
                    self.columns.set_favourite(id, *favourite);
                    self.bitmaps.set_favourite(id, *favourite);
                }
                ChangeOp::SetSeen { seen, .. } => {
                    self.columns.set_seen(id, *seen);
                    self.bitmaps.set_seen(id, *seen);
                }
                // `annotation` and comments are only stored in SQLite, so nothing in the index
                // changes.
                ChangeOp::SetAnnotation { .. }
                | ChangeOp::UpsertComment { .. }
                | ChangeOp::DeleteComment { .. } => {}
                ChangeOp::RenameItem { name, .. } => {
                    self.columns.rename(id, name);
                    name_touched.insert(id.0);
                }
                ChangeOp::MoveToTrash { .. } => {
                    self.columns.mark_trashed(id, true);
                    self.bitmaps.set_trashed(id, true);
                }
                ChangeOp::RestoreFromTrash { .. } => {
                    self.columns.mark_trashed(id, false);
                    self.bitmaps.set_trashed(id, false);
                }
            }
        }

        self.bitmaps.reconcile_tagged(maybe_untagged);
        let ratings = self.columns.rating.as_slice();
        resort_ids(&mut self.orders.by_rating_desc, &rating_touched, |a, b| {
            desc_value_order(ratings, a, b)
        });
        let names = self.columns.name_lower.as_slice();
        resort_ids(&mut self.orders.by_name_asc, &name_touched, |a, b| {
            name_order(names, a, b)
        });
        self.epoch += ops.len() as u64;
    }

    /// Publish the committed sync timestamps. A batch only changes one permutation.
    ///
    /// Small/medium batches (`K * 16 < N`) use an `O(N + K log K)` zero-reallocation backward
    /// two-pointer merge; huge bulk edits fall back to a full parallel sort.
    pub fn update_modified(&mut self, modified: &[(ItemId, i64)]) {
        let values = &mut self.columns.modified_at_ms;
        let order = &mut self.orders.by_modified_desc;
        if let &[(id, time)] = modified
            && (id.0 as usize) < values.len()
        {
            if values[id.0 as usize] == time {
                return;
            }
            // Search while the old value and old order still agree. The new
            // insertion point can then be found with another binary search.
            let find = |order: &[u32], values: &[i64]| {
                order.binary_search_by(|&other| desc_value_order(values, other, id.0))
            };
            let Ok(at) = find(order, values) else {
                values[id.0 as usize] = time;
                return;
            };
            order.remove(at);
            values[id.0 as usize] = time;
            if let Err(at) = find(order, values) {
                order.insert(at, id.0);
            }
            return;
        }
        if modified.is_empty() {
            return;
        }
        let mut touched = RoaringBitmap::new();
        for &(id, time) in modified {
            if let Some(value) = values.get_mut(id.0 as usize)
                && *value != time
            {
                *value = time;
                touched.insert(id.0);
            }
        }
        let k = touched.len() as usize;
        let n = order.len();
        if k == 0 || n <= 1 {
            return;
        }
        if k.saturating_mul(16) >= n {
            order.par_sort_unstable_by(|&a, &b| desc_value_order(values, a, b));
        } else {
            merge_modified_order(order, values, &touched);
        }
    }

    /// Apply committed pair states in order, then forget deleted tags. A missing
    /// assignment is None, otherwise the flag indicates a suggestion. The caller
    /// publishes the epoch after updating modification times.
    pub fn set_tag_states(
        &mut self,
        states: impl IntoIterator<Item = (ItemId, TagId, Option<bool>)>,
        dropped: &[TagId],
    ) {
        let mut maybe_untagged = RoaringBitmap::new();
        for (id, tag, state) in states {
            match state {
                Some(suggested) => {
                    self.bitmaps
                        .add_tag_deferred(id, tag, suggested, &mut maybe_untagged)
                }
                None => self
                    .bitmaps
                    .remove_tag_deferred(id, tag, &mut maybe_untagged),
            }
        }
        for &tag in dropped {
            self.bitmaps.drop_tag_deferred(tag, &mut maybe_untagged);
        }
        self.bitmaps.reconcile_tagged(maybe_untagged);
    }

    /// Set one assignment without bumping the epoch.
    pub fn set_tag_state(&mut self, id: ItemId, tag: TagId, state: Option<bool>) {
        self.set_tag_states([(id, tag, state)], &[]);
    }

    /// Forgets a deleted tag: both of its bitmaps go. Bumps `epoch`.
    pub fn drop_tag(&mut self, tag: TagId) {
        self.bitmaps.drop_tag(tag);
        self.epoch += 1;
    }

    /// Approximate heap footprint of the index in bytes: columns, inverted bitmaps, and the
    /// presorted permutations.
    pub fn estimated_heap_bytes(&self) -> usize {
        self.columns
            .estimated_heap_bytes()
            .saturating_add(self.bitmaps.estimated_heap_bytes())
            .saturating_add(permutations_heap_bytes(&self.orders))
    }

    /// Adds `id` to `folder_id` directly and to every ancestor's recursive bitmap.
    fn add_to_folder(&mut self, id: ItemId, folder_id: FolderId, parents: &ParentMap) {
        self.bitmaps
            .by_folder_direct
            .entry(folder_id)
            .or_default()
            .insert(id.0);
        let chain = ancestor_chain(folder_id, parents);
        for &folder in &chain {
            self.bitmaps
                .by_folder_recursive
                .entry(folder)
                .or_default()
                .insert(id.0);
        }
        self.sync_manual_orders(id, &chain);
    }

    /// Removes `id` from `folder_id`, and from each ancestor's recursive bitmap only when the
    /// item no longer belongs to any folder in that ancestor's subtree. `remaining` lists the
    /// folders that still hold `id` directly.
    fn remove_from_folder(
        &mut self,
        id: ItemId,
        folder_id: FolderId,
        remaining: &[FolderId],
        parents: &ParentMap,
    ) {
        if let Some(bucket) = self.bitmaps.by_folder_direct.get_mut(&folder_id) {
            bucket.remove(id.0);
        }
        let chain = ancestor_chain(folder_id, parents);
        for &ancestor in &chain {
            let still_member = remaining
                .iter()
                .any(|&folder| is_self_or_descendant(folder, ancestor, parents));
            if !still_member
                && let Some(bucket) = self.bitmaps.by_folder_recursive.get_mut(&ancestor)
            {
                bucket.remove(id.0);
            }
        }
        self.sync_manual_orders(id, &chain);
    }

    /// Appends `id` to every saved manual order for a folder that now contains it, and drops it
    /// from orders for folders that no longer do, so a manual order never hides a member.
    fn sync_all_manual_orders(&mut self, id: ItemId) {
        if self.orders.by_folder_manual.is_empty() {
            return;
        }
        let folders: Vec<FolderId> = self.orders.by_folder_manual.keys().copied().collect();
        self.sync_manual_orders(id, &folders);
    }

    /// [`LibraryIndex::sync_all_manual_orders`] restricted to `folders`.
    fn sync_manual_orders(&mut self, id: ItemId, folders: &[FolderId]) {
        let orders = &mut self.orders.by_folder_manual;
        let recursive = &self.bitmaps.by_folder_recursive;
        for folder in folders {
            let Some(order) = orders.get_mut(folder) else {
                continue;
            };
            let member = recursive
                .get(folder)
                .is_some_and(|bucket| bucket.contains(id.0));
            let existing = order.iter().position(|&candidate| candidate == id.0);
            match (member, existing) {
                (true, None) => order.push(id.0),
                (false, Some(at)) => {
                    order.remove(at);
                }
                _ => {}
            }
        }
    }

    /// Re-files one item in every permutation after its sort keys may have changed.
    fn resort_item(&mut self, id: ItemId) {
        let columns = &self.columns;
        let orders = &mut self.orders;
        let raw = id.0;
        resort_id(&mut orders.by_created_desc, raw, |a, b| {
            desc_value_order(columns.created_at_ms.as_slice(), a, b)
        });
        resort_id(&mut orders.by_modified_desc, raw, |a, b| {
            desc_value_order(columns.modified_at_ms.as_slice(), a, b)
        });
        resort_id(&mut orders.by_size_desc, raw, |a, b| {
            desc_value_order(columns.size_bytes.as_slice(), a, b)
        });
        resort_id(&mut orders.by_rating_desc, raw, |a, b| {
            desc_value_order(columns.rating.as_slice(), a, b)
        });
        resort_id(&mut orders.by_name_asc, raw, |a, b| {
            name_order(columns.name_lower.as_slice(), a, b)
        });
    }

    /// Evaluates every predicate in `filter`.
    ///
    /// When `filter.text_query` is set, the caller (`phoenixd`) resolves FTS5 hits via
    /// `phoenix-db` and passes them as `text_hits`; passing `None` with a non-empty
    /// `text_query` returns `Err(PhoenixError::InvalidInput)` rather than silently ignoring it.
    pub fn evaluate_filter(
        &self,
        filter: &Filter,
        text_hits: Option<&RoaringBitmap>,
    ) -> Result<RoaringBitmap> {
        let mut set = if filter.include_trashed {
            &self.bitmaps.all_active | &self.bitmaps.trashed
        } else {
            self.bitmaps.all_active.clone()
        };

        if let Some(folder_id) = filter.folder_id {
            let folder_map = if filter.include_subfolders {
                &self.bitmaps.by_folder_recursive
            } else {
                &self.bitmaps.by_folder_direct
            };
            match folder_map.get(&folder_id) {
                Some(bm) => set &= bm,
                None => return Ok(RoaringBitmap::new()),
            }
        }

        for pred in &filter.tags {
            let recursive_tag = |tag_id: &TagId| {
                self.bitmaps
                    .by_tag_recursive
                    .get(tag_id)
                    .or_else(|| self.bitmaps.by_tag.get(tag_id))
            };
            match pred {
                TagPredicate::Has(tag_id) => match recursive_tag(tag_id) {
                    Some(bm) => set &= bm,
                    None => return Ok(RoaringBitmap::new()),
                },
                TagPredicate::Not(tag_id) => {
                    if let Some(bm) = recursive_tag(tag_id) {
                        set -= bm;
                    }
                }
                TagPredicate::AnyOf(tag_ids) => {
                    let mut union = RoaringBitmap::new();
                    for id in tag_ids {
                        if let Some(bm) = recursive_tag(id) {
                            union |= bm;
                        }
                    }
                    set &= &union;
                }
                TagPredicate::AllOf(tag_ids) => {
                    for id in tag_ids {
                        match recursive_tag(id) {
                            Some(bm) => set &= bm,
                            None => return Ok(RoaringBitmap::new()),
                        }
                    }
                }
                TagPredicate::HasExact(tag_id) => match self.bitmaps.by_tag.get(tag_id) {
                    Some(bm) => set &= bm,
                    None => return Ok(RoaringBitmap::new()),
                },
                TagPredicate::NotExact(tag_id) => {
                    if let Some(bm) = self.bitmaps.by_tag.get(tag_id) {
                        set -= bm;
                    }
                }
                TagPredicate::Untagged => {
                    set -= &self.bitmaps.tagged;
                }
            }
        }

        if !filter.kinds.is_empty() {
            let mut union = RoaringBitmap::new();
            for kind in &filter.kinds {
                if let Some(bm) = self.bitmaps.by_kind.get(kind) {
                    union |= bm;
                }
            }
            set &= &union;
        }

        if !filter.extensions.is_empty() {
            let mut union = RoaringBitmap::new();
            for ext in &filter.extensions {
                let norm = normalize_ext(ext);
                if let Some(bm) = self.bitmaps.by_ext.get(&norm) {
                    union |= bm;
                }
            }
            set &= &union;
        }

        if !filter.oklab_bins.is_empty() {
            let mut union = RoaringBitmap::new();
            for bin in &filter.oklab_bins {
                if let Some(bm) = self.bitmaps.by_oklab_bin.get(bin) {
                    union |= bm;
                }
            }
            set &= &union;
        }

        if let Some(min_rating) = filter.min_rating {
            let min_r = clamp_rating(min_rating) as usize;
            let mut union = RoaringBitmap::new();
            for bm in &self.bitmaps.by_rating[min_r..=5] {
                union |= bm;
            }
            set &= &union;
        }

        if !filter.content_ratings.is_empty() {
            let mut union = RoaringBitmap::new();
            for cr in &filter.content_ratings {
                if let Some(bm) = self.bitmaps.by_content_rating.get(cr) {
                    union |= bm;
                }
            }
            set &= &union;
        }

        if filter.favourite_only {
            set &= &self.bitmaps.favourites;
        }
        if filter.unseen_only {
            set &= &self.bitmaps.unseen;
        }

        if let Some(q) = filter.text_query.as_deref()
            && !q.trim().is_empty()
        {
            let hits = text_hits.ok_or_else(|| {
                PhoenixError::InvalidInput(
                    "Filter::text_query requires precomputed FTS5 text_hits bitmap".into(),
                )
            })?;
            set &= hits;
        }

        Ok(set)
    }

    /// Filters, then orders the matches. Small match sets are sorted straight from the columns
    /// (`O(K log K)`); larger ones filter the presorted permutations (`O(N)`).
    pub fn execute_query(
        &self,
        query: &Query,
        text_hits: Option<&RoaringBitmap>,
    ) -> Result<QuerySnapshot> {
        self.execute_query_excluding(query, text_hits, &[])
    }

    /// Like [`Self::execute_query`], additionally excluding any item filed directly in any folder
    /// listed in `excluded_folders` (used by `phoenixd` to enforce password-locked folder trees
    /// without altering the positional wire `Filter` layout).
    pub fn execute_query_excluding(
        &self,
        query: &Query,
        text_hits: Option<&RoaringBitmap>,
        excluded_folders: &[FolderId],
    ) -> Result<QuerySnapshot> {
        let mut matched = self.evaluate_filter(&query.filter, text_hits)?;
        for folder_id in excluded_folders {
            if let Some(bm) = self.bitmaps.by_folder_direct.get(folder_id) {
                matched -= bm;
            }
        }
        let ordered = self.orders.materialize_sorted_with_columns(
            &matched,
            &self.columns,
            query.sort_key,
            query.sort_dir,
            query.filter.folder_id,
        );
        Ok(QuerySnapshot::from_ids(self.epoch, ordered))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{
        ColorSwatch, ContentRating, EagleId, MediaKind, Provenance, SortDir, SortKey,
        TagAssignment, TagId,
    };
    use std::time::Instant;

    fn item(id: u32) -> Item {
        Item {
            id: ItemId(id),
            eagle_id: EagleId(format!("i{id:013}")),
            name: format!("item {id:04}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 1_000 + u64::from(id),
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 1_000_000 + i64::from(id),
            modified_at_ms: 2_000_000 + i64::from(id),
            rating: (id % 6) as u8,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: true,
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

    fn tag_members(index: &LibraryIndex, tag: u32) -> Vec<u32> {
        index
            .bitmaps
            .by_tag
            .get(&TagId(tag))
            .map(|members| members.iter().collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_bulk_build_gives_the_bitmaps_an_item_by_item_upsert_would() {
        let mut items: Vec<Item> = (1..=40).map(item).collect();
        for (n, it) in items.iter_mut().enumerate() {
            let tag = |id, suggested| TagAssignment {
                tag_id: TagId(id),
                suggested,
                provenance: Provenance {
                    source: "t".into(),
                    updated_at_ms: 1,
                    confidence_bps: None,
                },
            };
            it.tags = vec![
                tag(1 + (n as u32 % 3), false),
                tag(10 + (n as u32 % 2), n % 5 == 0),
            ];
            it.favourite = n % 4 == 0;
            it.seen = n % 3 != 0;
            it.trashed_at_ms = (n % 7 == 0).then_some(5);
            it.ext = if n % 2 == 0 {
                "jpg".into()
            } else {
                "png".into()
            };
        }
        let built = LibraryIndex::build_from_items(&items, &[]);
        let mut stepwise = LibraryIndex::build_from_items(&[], &[]);
        for it in &items {
            stepwise.upsert_item(it);
        }
        assert_eq!(built.bitmaps.by_tag, stepwise.bitmaps.by_tag);
        assert_eq!(built.bitmaps.tagged, stepwise.bitmaps.tagged);
        assert_eq!(
            built.bitmaps.by_suggested_tag,
            stepwise.bitmaps.by_suggested_tag
        );
        assert_eq!(built.bitmaps.by_ext, stepwise.bitmaps.by_ext);
        assert_eq!(built.bitmaps.by_kind, stepwise.bitmaps.by_kind);
        assert_eq!(built.bitmaps.all_active, stepwise.bitmaps.all_active);
        assert_eq!(built.bitmaps.trashed, stepwise.bitmaps.trashed);
        assert_eq!(built.bitmaps.favourites, stepwise.bitmaps.favourites);
        assert_eq!(built.bitmaps.unseen, stepwise.bitmaps.unseen);
        assert_eq!(built.bitmaps.by_rating, stepwise.bitmaps.by_rating);
    }

    #[test]
    fn metadata_edits_match_a_rebuild_including_ties_suggestions_and_trash() {
        let mut items: Vec<_> = (1..=40).map(item).collect();
        let tag = |id, suggested| TagAssignment {
            tag_id: TagId(id),
            suggested,
            provenance: Provenance {
                source: "test".into(),
                updated_at_ms: 1,
                confidence_bps: None,
            },
        };
        items[15].folders = vec![FolderId(2)];
        items[15].tags = vec![tag(1, false), tag(2, true)];
        let folders = [folder(1, None), folder(2, Some(1))];
        let mut index = LibraryIndex::build_from_items(&items, &folders);
        for (step, time) in [9_000_000, 2_000_009, 2_000_009, 0].into_iter().enumerate() {
            let it = &mut items[15];
            let old = it.tags.clone();
            it.modified_at_ms = time;
            it.tags = vec![tag(2, false), tag(3, step == 0)];
            it.name = format!("item {step:04}");
            it.rating = step as u8;
            it.seen = step % 2 == 0;
            it.favourite = !it.seen;
            it.trashed_at_ms = (step == 1).then_some(4);
            index.update_metadata(it, &old);
            let fresh = LibraryIndex::build_from_items(&items, &folders);
            for id in 1..=3 {
                assert_eq!(tag_members(&index, id), tag_members(&fresh, id));
                let suggested = |index: &LibraryIndex| {
                    index
                        .bitmaps
                        .by_suggested_tag
                        .get(&TagId(id))
                        .is_some_and(|ids| ids.contains(16))
                };
                assert_eq!(suggested(&index), suggested(&fresh));
            }
            assert_eq!(index.bitmaps.unseen, fresh.bitmaps.unseen);
            assert_eq!(index.bitmaps.tagged, fresh.bitmaps.tagged);
            assert_eq!(index.bitmaps.favourites, fresh.bitmaps.favourites);
            assert_eq!(index.bitmaps.trashed, fresh.bitmaps.trashed);
            assert_eq!(index.bitmaps.all_active, fresh.bitmaps.all_active);
            assert_eq!(
                index.bitmaps.by_folder_recursive,
                fresh.bitmaps.by_folder_recursive
            );
            assert_eq!(index.bitmaps.by_rating, fresh.bitmaps.by_rating);
            assert_eq!(index.orders.by_rating_desc, fresh.orders.by_rating_desc);
            assert_eq!(index.orders.by_name_asc, fresh.orders.by_name_asc);
            assert_eq!(index.orders.by_modified_desc, fresh.orders.by_modified_desc);
        }
    }

    #[test]
    fn tag_edits_move_the_bitmaps_and_the_modified_order() {
        let items: Vec<Item> = (1..=4).map(item).collect();
        let mut index = LibraryIndex::build_from_items(&items, &[]);
        // Item 1 is the oldest by `modified_at_ms`; stamp it newest.
        index.set_tag_state(ItemId(1), TagId(7), Some(false));
        index.update_modified(&[(ItemId(1), 9_000_000)]);
        assert_eq!(tag_members(&index, 7), vec![1]);
        assert_eq!(index.columns.modified_at_ms[1], 9_000_000);
        assert_eq!(index.orders.by_modified_desc.first(), Some(&1));
        // A batch skips the per-item resort and fixes the order once.
        index.set_tag_state(ItemId(2), TagId(7), Some(false));
        index.set_tag_state(ItemId(1), TagId(7), None);
        index.update_modified(&[(ItemId(2), 9_500_000), (ItemId(1), 9_600_000)]);
        assert_eq!(tag_members(&index, 7), vec![2]);
        assert_eq!(index.orders.by_modified_desc[..2], [1, 2]);
    }

    #[test]
    fn batch_tag_states_match_sequential_edits_and_rebuild() {
        let mut items: Vec<_> = (1..=5).map(item).collect();
        items[0].tags = vec![tag(1, false)];
        items[1].tags = vec![tag(1, false), tag(2, false)];
        items[2].tags = vec![tag(3, false)];
        items[3].tags = vec![tag(3, true), tag(4, false)];
        items[4].tags = vec![tag(4, false), tag(5, false)];
        let mut batch = LibraryIndex::build_from_items(&items, &[]);
        let mut sequential = LibraryIndex::build_from_items(&items, &[]);
        let states = [
            (ItemId(1), TagId(1), None),
            (ItemId(1), TagId(1), None),
            (ItemId(1), TagId(1), Some(false)),
            (ItemId(2), TagId(1), None),
            (ItemId(3), TagId(3), Some(true)),
            (ItemId(4), TagId(3), Some(false)),
            (ItemId(4), TagId(3), None),
            (ItemId(5), TagId(4), Some(true)),
        ];
        let dropped = [TagId(4), TagId(2), TagId(4)];
        let epoch = batch.epoch;
        batch.set_tag_states(states, &dropped);
        assert_eq!(batch.epoch, epoch);
        for (id, tag, state) in states {
            sequential.set_tag_state(id, tag, state);
        }
        for tag in dropped {
            sequential.drop_tag(tag);
        }
        assert_eq!(batch.bitmaps.by_tag, sequential.bitmaps.by_tag);
        assert_eq!(
            batch.bitmaps.by_suggested_tag,
            sequential.bitmaps.by_suggested_tag
        );
        assert_eq!(batch.bitmaps.tagged, sequential.bitmaps.tagged);

        items[1].tags.clear();
        items[2].tags = vec![tag(3, true)];
        items[3].tags.clear();
        items[4].tags = vec![tag(5, false)];
        let fresh = LibraryIndex::build_from_items(&items, &[]);
        assert_eq!(batch.bitmaps.tagged, fresh.bitmaps.tagged);
        for tag in 1..=5 {
            assert_eq!(tag_members(&batch, tag), tag_members(&fresh, tag));
            let suggested = |index: &LibraryIndex| {
                index
                    .bitmaps
                    .by_suggested_tag
                    .get(&TagId(tag))
                    .cloned()
                    .unwrap_or_default()
            };
            assert_eq!(suggested(&batch), suggested(&fresh));
        }
    }

    #[test]
    fn set_tag_state_and_drop_tag_follow_the_database() {
        let mut index = LibraryIndex::build_from_items(&[item(1), item(2)], &[]);
        index.set_tag_state(ItemId(1), TagId(3), Some(false));
        index.set_tag_state(ItemId(2), TagId(3), Some(true));
        assert_eq!(tag_members(&index, 3), vec![1]);
        assert!(index.bitmaps.by_suggested_tag[&TagId(3)].contains(2));
        index.set_tag_state(ItemId(1), TagId(3), None);
        index.set_tag_state(ItemId(2), TagId(3), Some(false));
        assert_eq!(tag_members(&index, 3), vec![2]);
        assert!(!index.bitmaps.by_suggested_tag[&TagId(3)].contains(2));
        let epoch = index.epoch;
        index.drop_tag(TagId(3));
        assert!(tag_members(&index, 3).is_empty());
        assert!(!index.bitmaps.by_suggested_tag.contains_key(&TagId(3)));
        assert_eq!(index.epoch, epoch + 1);
    }

    fn folder(id: u32, parent: Option<u32>) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: None,
            parent_id: parent.map(FolderId),
            name: format!("folder {id}"),
            description: None,
            tags: vec![],
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: None,
        }
    }

    fn tag(tag_id: u32, suggested: bool) -> TagAssignment {
        TagAssignment {
            tag_id: TagId(tag_id),
            suggested,
            provenance: Provenance {
                source: "test".into(),
                updated_at_ms: 0,
                confidence_bps: None,
            },
        }
    }

    fn swatch(bin: u8, ratio: f32) -> ColorSwatch {
        ColorSwatch {
            r: 0,
            g: 0,
            b: 0,
            ratio,
            oklab_bin: bin,
        }
    }

    fn ids(index: &LibraryIndex, filter: Filter, hits: Option<&RoaringBitmap>) -> Vec<u32> {
        index
            .evaluate_filter(&filter, hits)
            .expect("filter evaluates")
            .iter()
            .collect()
    }

    fn query(index: &LibraryIndex, filter: Filter, key: SortKey, dir: SortDir) -> Vec<u32> {
        let query = Query {
            filter,
            sort_key: key,
            sort_dir: dir,
        };
        let snapshot = index.execute_query(&query, None).expect("query executes");
        let mut out = Vec::new();
        let mut offset = 0;
        while offset < snapshot.total_count() {
            let window = snapshot.window(offset, 1000);
            offset += window.len() as u32;
            out.extend(window.into_iter().map(|id| id.0));
        }
        out
    }

    #[test]
    fn build_from_items_populates_columns_bitmaps_and_orders() {
        // 1 -> 2 -> 3 hierarchy so recursive membership has to span two levels.
        let folders = [folder(1, None), folder(2, Some(1)), folder(3, Some(2))];
        let mut items = vec![item(0), item(1), item(2), item(3)];
        items[0].folders = vec![FolderId(3)];
        items[1].folders = vec![FolderId(2)];
        items[1].trashed_at_ms = Some(1_700_000_000_000);
        items[2].folders = vec![FolderId(1)];
        items[2].favourite = true;

        let index = LibraryIndex::build_from_items(&items, &folders);

        assert_eq!(index.epoch, INITIAL_EPOCH);
        assert_eq!(index.columns.len(), 4);
        assert_eq!(index.columns.name_lower[0], "item 0000");
        assert_eq!(index.columns.created_at_ms[3], 1_000_003);
        assert!(index.columns.trashed[1]);

        assert_eq!(
            index.bitmaps.all_active.iter().collect::<Vec<_>>(),
            vec![0, 2, 3]
        );
        assert_eq!(index.bitmaps.trashed.iter().collect::<Vec<_>>(), vec![1]);
        assert_eq!(index.bitmaps.favourites.iter().collect::<Vec<_>>(), vec![2]);
        assert_eq!(
            index.bitmaps.by_folder_direct[&FolderId(3)]
                .iter()
                .collect::<Vec<_>>(),
            vec![0]
        );
        // Recursive unions include every ancestor and still count the trashed item.
        assert_eq!(
            index.bitmaps.by_folder_recursive[&FolderId(2)]
                .iter()
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(
            index.bitmaps.by_folder_recursive[&FolderId(1)]
                .iter()
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        // Trashed items stay in the permutations so `include_trashed` queries can order them.
        assert_eq!(index.orders.by_created_desc, vec![3, 2, 1, 0]);
        assert_eq!(index.orders.by_name_asc, vec![0, 1, 2, 3]);
        assert_eq!(
            index.orders.by_rating_desc,
            vec![3, 2, 1, 0],
            "ratings 3,0,2,3 descending with id ascending on ties"
        );
        assert!(index.estimated_heap_bytes() > 0);
    }

    #[test]
    fn build_from_items_with_no_items_still_maps_folders() {
        let folders = [folder(7, None), folder(8, Some(7))];
        let index = LibraryIndex::build_from_items(&[], &folders);
        assert_eq!(index.epoch, INITIAL_EPOCH);
        assert_eq!(index.columns.len(), 0);
        assert!(index.bitmaps.by_folder_recursive[&FolderId(7)].is_empty());
        assert!(index.orders.by_created_desc.is_empty());
    }

    #[test]
    fn upsert_item_updates_every_structure_and_bumps_epoch() {
        let folders = [folder(1, None), folder(2, Some(1))];
        let mut index = LibraryIndex::build_from_items(&[], &folders);
        assert_eq!(index.epoch, INITIAL_EPOCH);

        let mut updated = item(5);
        updated.folders = vec![FolderId(2)];
        updated.tags = vec![tag(10, false)];
        updated.rating = 4;
        index.upsert_item(&updated);
        assert_eq!(index.epoch, INITIAL_EPOCH + 1);
        assert!(index.bitmaps.all_active.contains(5));
        assert!(index.bitmaps.by_folder_recursive[&FolderId(1)].contains(5));
        assert!(index.bitmaps.by_rating[4].contains(5));
        assert_eq!(index.orders.by_rating_desc, vec![5]);

        // Overwrite in place: stale bits must not survive.
        updated.rating = 0;
        updated.favourite = true;
        updated.seen = false;
        index.upsert_item(&updated);
        assert_eq!(index.epoch, INITIAL_EPOCH + 2);
        assert!(!index.bitmaps.by_rating[4].contains(5));
        assert!(index.bitmaps.by_rating[0].contains(5));
        assert!(index.bitmaps.favourites.contains(5));
        assert!(index.bitmaps.unseen.contains(5));
        assert_eq!(index.orders.by_rating_desc, vec![5]);
        assert_eq!(index.bitmaps.by_rating[0].len(), 1);
    }

    #[test]
    fn tag_ops_move_between_confirmed_and_suggested_buckets() {
        let mut index = LibraryIndex::build_from_items(&[item(0)], &[]);
        let start = index.epoch;

        index.apply_change_op(
            &ChangeOp::AddTag {
                item_id: ItemId(0),
                tag_id: TagId(10),
                suggested: true,
                provenance: Provenance {
                    source: "ai".into(),
                    updated_at_ms: 0,
                    confidence_bps: Some(9000),
                },
            },
            &[],
        );
        assert_eq!(index.epoch, start + 1);
        assert!(index.bitmaps.by_suggested_tag[&TagId(10)].contains(0));
        assert!(!index.bitmaps.by_tag.contains_key(&TagId(10)));

        index.apply_change_op(
            &ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(0),
                tag_id: TagId(10),
            },
            &[],
        );
        assert!(index.bitmaps.by_tag[&TagId(10)].contains(0));
        assert!(!index.bitmaps.by_suggested_tag[&TagId(10)].contains(0));

        index.apply_change_op(
            &ChangeOp::RemoveTag {
                item_id: ItemId(0),
                tag_id: TagId(10),
            },
            &[],
        );
        assert!(!index.bitmaps.by_tag[&TagId(10)].contains(0));
        assert_eq!(index.epoch, start + 3);
    }

    #[test]
    fn folder_ops_keep_recursive_membership_exact() {
        // 1 -> 2 -> 3, plus sibling 4 under 1.
        let folders = [
            folder(1, None),
            folder(2, Some(1)),
            folder(3, Some(2)),
            folder(4, Some(1)),
        ];
        let mut fourth = item(0);
        fourth.folders = vec![FolderId(1)];
        let mut index = LibraryIndex::build_from_items(&[fourth], &folders);

        index.apply_change_op(
            &ChangeOp::AddToFolder {
                item_id: ItemId(0),
                folder_id: FolderId(3),
            },
            &folders,
        );
        assert!(index.bitmaps.by_folder_direct[&FolderId(3)].contains(0));
        for id in [3, 2, 1] {
            assert!(
                index.bitmaps.by_folder_recursive[&FolderId(id)].contains(0),
                "ancestor {id} gains the item"
            );
        }

        // Removing the deep membership keeps every ancestor covered by the direct membership.
        index.apply_change_op(
            &ChangeOp::RemoveFromFolder {
                item_id: ItemId(0),
                folder_id: FolderId(3),
            },
            &folders,
        );
        assert!(!index.bitmaps.by_folder_direct[&FolderId(3)].contains(0));
        assert!(!index.bitmaps.by_folder_recursive[&FolderId(3)].contains(0));
        assert!(!index.bitmaps.by_folder_recursive[&FolderId(2)].contains(0));
        assert!(index.bitmaps.by_folder_recursive[&FolderId(1)].contains(0));

        // Moving the only membership out of the subtree clears the old ancestors.
        index.apply_change_op(
            &ChangeOp::RemoveFromFolder {
                item_id: ItemId(0),
                folder_id: FolderId(1),
            },
            &folders,
        );
        assert!(!index.bitmaps.by_folder_recursive[&FolderId(1)].contains(0));

        index.apply_change_op(
            &ChangeOp::AddToFolder {
                item_id: ItemId(0),
                folder_id: FolderId(4),
            },
            &folders,
        );
        assert!(index.bitmaps.by_folder_recursive[&FolderId(4)].contains(0));
        assert!(index.bitmaps.by_folder_recursive[&FolderId(1)].contains(0));
        assert!(!index.bitmaps.by_folder_recursive[&FolderId(2)].contains(0));
    }

    #[test]
    fn scalar_ops_update_columns_bitmaps_and_orders() {
        let mut index = LibraryIndex::build_from_items(&[item(0), item(1)], &[]);
        let start = index.epoch;

        index.apply_change_op(
            &ChangeOp::SetRating {
                item_id: ItemId(0),
                rating: 5,
            },
            &[],
        );
        assert_eq!(index.columns.rating[0], 5);
        assert!(index.bitmaps.by_rating[5].contains(0));
        assert!(!index.bitmaps.by_rating[0].contains(0));
        assert_eq!(
            index.orders.by_rating_desc,
            vec![0, 1],
            "rating 5 outranks rating 1"
        );

        index.apply_change_op(
            &ChangeOp::RenameItem {
                item_id: ItemId(1),
                name: "AAA".into(),
            },
            &[],
        );
        assert_eq!(index.columns.name_lower[1], "aaa");
        assert_eq!(index.orders.by_name_asc, vec![1, 0]);

        index.apply_change_op(
            &ChangeOp::SetContentRating {
                item_id: ItemId(1),
                rating: ContentRating::Explicit,
            },
            &[],
        );
        assert_eq!(index.columns.content_rating[1], ContentRating::Explicit);
        assert!(index.bitmaps.by_content_rating[&ContentRating::Explicit].contains(1));
        assert!(!index.bitmaps.by_content_rating[&ContentRating::Safe].contains(1));

        index.apply_change_op(
            &ChangeOp::SetFavourite {
                item_id: ItemId(0),
                favourite: true,
            },
            &[],
        );
        assert!(index.columns.favourite[0]);
        assert!(index.bitmaps.favourites.contains(0));

        index.apply_change_op(
            &ChangeOp::SetSeen {
                item_id: ItemId(1),
                seen: false,
            },
            &[],
        );
        assert!(!index.columns.seen[1]);
        assert!(index.bitmaps.unseen.contains(1));

        index.apply_change_op(&ChangeOp::MoveToTrash { item_id: ItemId(0) }, &[]);
        assert!(index.columns.trashed[0]);
        assert!(index.bitmaps.trashed.contains(0));
        assert!(!index.bitmaps.all_active.contains(0));

        index.apply_change_op(&ChangeOp::RestoreFromTrash { item_id: ItemId(0) }, &[]);
        assert!(!index.columns.trashed[0]);
        assert!(!index.bitmaps.trashed.contains(0));
        assert!(index.bitmaps.all_active.contains(0));

        index.apply_change_op(
            &ChangeOp::SetAnnotation {
                item_id: ItemId(0),
                annotation: Some("note".into()),
            },
            &[],
        );
        assert_eq!(index.epoch, start + 8);
    }

    fn filterable_fixture() -> LibraryIndex {
        let folders = [folder(1, None), folder(2, Some(1))];
        let mut items = vec![item(0), item(1), item(2), item(3)];

        items[0].folders = vec![FolderId(2)];
        items[0].tags = vec![tag(10, false)];
        items[0].rating = 5;
        items[0].content_rating = ContentRating::Explicit;
        items[0].favourite = true;
        items[0].seen = false;
        items[0].palettes = vec![swatch(5, 1.0)];

        items[1].folders = vec![FolderId(1)];
        items[1].tags = vec![tag(10, true), tag(11, false)];
        items[1].kind = MediaKind::Video;
        items[1].ext = "mp4".into();
        items[1].rating = 3;
        items[1].palettes = vec![swatch(7, 1.0)];

        items[2].folders = vec![FolderId(1)];
        items[2].kind = MediaKind::AnimatedImage;
        items[2].ext = "gif".into();
        items[2].rating = 0;
        items[2].content_rating = ContentRating::Unrated;
        items[2].trashed_at_ms = Some(1_700_000_000_000);
        items[2].palettes = vec![swatch(5, 1.0)];

        items[3].tags = vec![tag(11, false)];
        items[3].kind = MediaKind::Other;
        items[3].ext = "JPG".into();
        items[3].rating = 1;
        items[3].content_rating = ContentRating::Suggestive;
        items[3].favourite = true;

        LibraryIndex::build_from_items(&items, &folders)
    }

    #[test]
    fn every_filter_predicate_narrows_the_match_set() {
        let index = filterable_fixture();

        // Default: active items only.
        assert_eq!(ids(&index, Filter::default(), None), vec![0, 1, 3]);

        let trashed = Filter {
            include_trashed: true,
            ..Filter::default()
        };
        assert_eq!(ids(&index, trashed.clone(), None), vec![0, 1, 2, 3]);

        for (filter, expected) in [
            (
                Filter {
                    folder_id: Some(FolderId(1)),
                    include_subfolders: true,
                    ..Filter::default()
                },
                vec![0, 1],
            ),
            (
                Filter {
                    folder_id: Some(FolderId(1)),
                    ..Filter::default()
                },
                vec![1],
            ),
            (
                Filter {
                    folder_id: Some(FolderId(99)),
                    include_subfolders: true,
                    ..Filter::default()
                },
                vec![],
            ),
            (
                Filter {
                    tags: vec![TagPredicate::Has(TagId(10))],
                    ..Filter::default()
                },
                vec![0],
            ),
            (
                Filter {
                    tags: vec![TagPredicate::Not(TagId(10))],
                    include_trashed: true,
                    ..Filter::default()
                },
                vec![1, 2, 3],
            ),
            (
                Filter {
                    tags: vec![TagPredicate::AnyOf(vec![TagId(10), TagId(11)])],
                    ..Filter::default()
                },
                vec![0, 1, 3],
            ),
            (
                Filter {
                    tags: vec![TagPredicate::AllOf(vec![TagId(10), TagId(11)])],
                    ..Filter::default()
                },
                vec![],
            ),
            (
                Filter {
                    tags: vec![TagPredicate::Untagged],
                    include_trashed: true,
                    ..Filter::default()
                },
                vec![2],
            ),
            (
                Filter {
                    kinds: vec![MediaKind::Video],
                    ..Filter::default()
                },
                vec![1],
            ),
            (
                Filter {
                    kinds: vec![MediaKind::Image, MediaKind::Other],
                    ..Filter::default()
                },
                vec![0, 3],
            ),
            (
                Filter {
                    extensions: vec!["PNG".into(), ".jpg".into()],
                    ..Filter::default()
                },
                vec![0, 3],
            ),
            (
                Filter {
                    oklab_bins: vec![5],
                    include_trashed: true,
                    ..Filter::default()
                },
                vec![0, 2],
            ),
            (
                Filter {
                    min_rating: Some(3),
                    ..Filter::default()
                },
                vec![0, 1],
            ),
            (
                Filter {
                    min_rating: Some(9),
                    ..Filter::default()
                },
                vec![0],
            ),
            (
                Filter {
                    content_ratings: vec![ContentRating::Explicit],
                    ..Filter::default()
                },
                vec![0],
            ),
            (
                Filter {
                    favourite_only: true,
                    ..Filter::default()
                },
                vec![0, 3],
            ),
            (
                Filter {
                    unseen_only: true,
                    ..Filter::default()
                },
                vec![0],
            ),
        ] {
            assert_eq!(ids(&index, filter.clone(), None), expected, "{filter:?}");
        }

        // FTS hits intersect, and a text query without precomputed hits is rejected.
        let mut hits = RoaringBitmap::new();
        hits.insert(1);
        hits.insert(3);
        let text = Filter {
            text_query: Some("item".into()),
            ..Filter::default()
        };
        assert_eq!(ids(&index, text.clone(), Some(&hits)), vec![1, 3]);
        assert!(index.evaluate_filter(&text, None).is_err());

        let blank = Filter {
            text_query: Some("   ".into()),
            ..Filter::default()
        };
        assert_eq!(ids(&index, blank, None), vec![0, 1, 3]);
    }

    #[test]
    fn every_sort_key_orders_both_directions() {
        let folders = [folder(1, None), folder(2, Some(1))];
        let mut items: Vec<Item> = (0..8).map(item).collect();
        let created = [50i64, 10, 50, 30, 90, 10, 70, 20];
        let modified = [5i64, 5, 3, 9, 1, 5, 3, 3];
        let sizes = [100u64, 200, 100, 400, 300, 200, 0, 400];
        let ratings = [3u8, 5, 0, 5, 3, 3, 5, 0];
        let names = [
            "beta", "alpha", "Alpha2", "gamma", "alpha", "Beta", "", "delta",
        ];
        for (i, it) in items.iter_mut().enumerate() {
            it.created_at_ms = created[i];
            it.modified_at_ms = modified[i];
            it.size_bytes = sizes[i];
            it.rating = ratings[i];
            it.name = names[i].into();
            if i % 2 == 0 {
                it.folders = vec![FolderId(1)];
            } else {
                it.folders = vec![FolderId(2)];
            }
        }
        // Names are stored lowercased.
        for it in &mut items {
            it.name = it.name.to_lowercase();
        }

        let mut index = LibraryIndex::build_from_items(&items, &folders);
        let manual: Vec<u32> = vec![3, 0, 7, 5, 1, 2, 6, 4];
        index.set_folder_manual_order(FolderId(1), manual.clone());

        let all = (0..8u32).collect::<Vec<_>>();
        let by_key = |key: SortKey| -> Vec<u32> {
            let mut out = all.clone();
            match key {
                SortKey::CreatedAt => out.sort_by(|&a, &b| {
                    created[b as usize]
                        .cmp(&created[a as usize])
                        .then_with(|| a.cmp(&b))
                }),
                SortKey::ModifiedAt => out.sort_by(|&a, &b| {
                    modified[b as usize]
                        .cmp(&modified[a as usize])
                        .then_with(|| a.cmp(&b))
                }),
                SortKey::SizeBytes => out.sort_by(|&a, &b| {
                    sizes[b as usize]
                        .cmp(&sizes[a as usize])
                        .then_with(|| a.cmp(&b))
                }),
                SortKey::Rating => out.sort_by(|&a, &b| {
                    ratings[b as usize]
                        .cmp(&ratings[a as usize])
                        .then_with(|| a.cmp(&b))
                }),
                SortKey::Name => out.sort_by(|&a, &b| {
                    let left = names[a as usize].to_lowercase();
                    let right = names[b as usize].to_lowercase();
                    left.cmp(&right).then_with(|| a.cmp(&b))
                }),
                // Manual order only applies to items inside the active folder.
                SortKey::ManualFolderOrder => {
                    out = manual
                        .iter()
                        .copied()
                        .filter(|id| id % 2 == 0)
                        .collect::<Vec<_>>()
                }
                SortKey::Random(_) => unreachable!("random is checked separately"),
            }
            out
        };

        for key in [
            SortKey::CreatedAt,
            SortKey::ModifiedAt,
            SortKey::SizeBytes,
            SortKey::Rating,
            SortKey::Name,
            SortKey::ManualFolderOrder,
        ] {
            let mut descending = by_key(key);
            let mut ascending = descending.clone();
            let reverse_for_asc = matches!(
                key,
                SortKey::CreatedAt | SortKey::ModifiedAt | SortKey::SizeBytes | SortKey::Rating
            );
            if reverse_for_asc {
                ascending.reverse();
            } else {
                descending.reverse();
            }
            let filter = if key == SortKey::ManualFolderOrder {
                Filter {
                    folder_id: Some(FolderId(1)),
                    ..Filter::default()
                }
            } else {
                Filter::default()
            };
            assert_eq!(
                query(&index, filter.clone(), key, SortDir::Desc),
                descending,
                "descending order for {key:?}"
            );
            assert_eq!(
                query(&index, filter, key, SortDir::Asc),
                ascending,
                "ascending order for {key:?}"
            );
        }

        for seed in [1u64, 7, 42] {
            let first = query(
                &index,
                Filter::default(),
                SortKey::Random(seed),
                SortDir::Asc,
            );
            let again = query(
                &index,
                Filter::default(),
                SortKey::Random(seed),
                SortDir::Desc,
            );
            assert_eq!(
                first, again,
                "random order is deterministic and dir-agnostic"
            );
            let mut sorted = first.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, all);
        }
        let mut distinct = std::collections::HashSet::new();
        assert!(
            distinct.insert(query(
                &index,
                Filter::default(),
                SortKey::Random(1),
                SortDir::Asc
            )) && distinct.insert(query(
                &index,
                Filter::default(),
                SortKey::Random(2),
                SortDir::Asc
            )),
            "different seeds shuffle differently"
        );
    }

    #[test]
    fn incremental_upserts_keep_permutations_sorted() {
        let folders = [folder(1, None)];
        let mut index = LibraryIndex::build_from_items(&[], &folders);

        let mut names = ["delta", "alpha", "charlie", "bravo", "echo", "foxtrot"];
        for (id, name) in names.iter_mut().enumerate() {
            let mut it = item(id as u32);
            it.name = (*name).into();
            it.created_at_ms = (id as i64 % 3) * 10;
            it.rating = (id % 3) as u8;
            index.upsert_item(&it);
        }

        // Mutating an existing item re-files it without disturbing the rest.
        let mut renamed = item(0);
        renamed.name = "aardvark".into();
        renamed.created_at_ms = 0;
        index.upsert_item(&renamed);

        assert_eq!(index.orders.by_name_asc, vec![0, 1, 3, 2, 4, 5]);
        let mut by_created = index.orders.by_created_desc.clone();
        assert_eq!(by_created, vec![2, 5, 1, 4, 0, 3]);
        by_created.sort_unstable();
        assert_eq!(by_created, vec![0, 1, 2, 3, 4, 5]);
        assert!(index.orders.by_rating_desc.windows(2).all(|w| {
            index.columns.rating[w[0] as usize] >= index.columns.rating[w[1] as usize]
        }));
    }

    #[test]
    fn incremental_and_rebuilt_permutations_agree() {
        let (items, folders) = synthetic_library(64);
        let bulk = LibraryIndex::build_from_items(&items, &folders);

        let mut hydrated = LibraryIndex::build_from_items(&[], &folders);
        for item in &items {
            hydrated.upsert_item(item);
        }
        assert_eq!(
            hydrated.orders.by_created_desc, bulk.orders.by_created_desc,
            "incremental inserts keep the created order identical to a bulk rebuild"
        );
        assert_eq!(
            hydrated.orders.by_modified_desc,
            bulk.orders.by_modified_desc
        );
        assert_eq!(hydrated.orders.by_size_desc, bulk.orders.by_size_desc);
        assert_eq!(hydrated.orders.by_rating_desc, bulk.orders.by_rating_desc);
        assert_eq!(hydrated.orders.by_name_asc, bulk.orders.by_name_asc);
        assert_eq!(hydrated.epoch, INITIAL_EPOCH + items.len() as u64);

        let epoch = hydrated.epoch;
        hydrated.rebuild_orders();
        assert_eq!(
            hydrated.epoch, epoch,
            "rebuilding orders is not a data change"
        );
        assert_eq!(hydrated.orders.by_created_desc, bulk.orders.by_created_desc);
        assert_eq!(hydrated.orders.by_name_asc, bulk.orders.by_name_asc);
    }

    #[test]
    fn resort_never_duplicates_an_id_whose_key_moved() {
        let mut items = vec![item(0), item(1), item(2)];
        items[0].name = "aaa".into();
        items[1].name = "mmm".into();
        items[2].name = "zzz".into();
        items[0].rating = 5;
        items[1].rating = 4;
        items[2].rating = 3;
        let mut index = LibraryIndex::build_from_items(&items, &[]);
        assert_eq!(index.orders.by_name_asc, vec![0, 1, 2]);
        assert_eq!(index.orders.by_rating_desc, vec![0, 1, 2]);

        // Renaming the first item past the others must move its entry, not copy it.
        index.apply_change_op(
            &ChangeOp::RenameItem {
                item_id: ItemId(0),
                name: "zzzz".into(),
            },
            &[],
        );
        assert_eq!(index.orders.by_name_asc, vec![1, 2, 0]);
        assert_eq!(index.orders.by_name_asc.len(), 3);

        // Dropping the last item's rating below the others moves it the same way.
        index.apply_change_op(
            &ChangeOp::SetRating {
                item_id: ItemId(2),
                rating: 1,
            },
            &[],
        );
        assert_eq!(index.orders.by_rating_desc, vec![0, 1, 2]);
        assert_eq!(index.orders.by_rating_desc.len(), 3);

        // An upsert that changes every sort key still leaves one entry per item.
        let mut rewritten = item(1);
        rewritten.name = "0000".into();
        rewritten.rating = 0;
        rewritten.created_at_ms = 0;
        index.upsert_item(&rewritten);
        for order in [
            &index.orders.by_name_asc,
            &index.orders.by_created_desc,
            &index.orders.by_rating_desc,
            &index.orders.by_modified_desc,
            &index.orders.by_size_desc,
        ] {
            let mut sorted = order.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, vec![0, 1, 2], "no duplicates or drops: {order:?}");
        }
        // "0000" < "zzz" < "zzzz"
        assert_eq!(index.orders.by_name_asc, vec![1, 2, 0]);
    }

    #[test]
    fn manual_folder_orders_stay_complete_as_membership_changes() {
        let folders = [folder(1, None), folder(2, Some(1))];
        let mut a = item(0);
        a.folders = vec![FolderId(1)];
        let mut b = item(1);
        b.folders = vec![FolderId(2)];
        let mut index = LibraryIndex::build_from_items(&[a, b], &folders);

        // Saving an order that omits a current member appends the missing member.
        index.set_folder_manual_order(FolderId(1), vec![0]);
        let subfolder = Filter {
            folder_id: Some(FolderId(1)),
            include_subfolders: true,
            ..Filter::default()
        };
        assert_eq!(
            query(
                &index,
                subfolder.clone(),
                SortKey::ManualFolderOrder,
                SortDir::Asc
            ),
            vec![0, 1]
        );

        // A member that arrives through an upsert joins the saved order at the end.
        let mut c = item(2);
        c.folders = vec![FolderId(1)];
        index.upsert_item(&c);
        assert_eq!(
            query(
                &index,
                subfolder.clone(),
                SortKey::ManualFolderOrder,
                SortDir::Asc
            ),
            vec![0, 1, 2]
        );

        // Members that arrive through change ops are appended too.
        index.apply_change_op(
            &ChangeOp::RemoveFromFolder {
                item_id: ItemId(2),
                folder_id: FolderId(1),
            },
            &folders,
        );
        assert_eq!(
            query(
                &index,
                subfolder.clone(),
                SortKey::ManualFolderOrder,
                SortDir::Asc
            ),
            vec![0, 1]
        );
        index.apply_change_op(
            &ChangeOp::AddToFolder {
                item_id: ItemId(2),
                folder_id: FolderId(2),
            },
            &folders,
        );
        assert_eq!(
            query(&index, subfolder, SortKey::ManualFolderOrder, SortDir::Asc),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn estimated_heap_bytes_tracks_growth() {
        let mut index = LibraryIndex::build_from_items(&[item(0)], &[]);
        let start = index.estimated_heap_bytes();
        assert!(start > 0);

        let items: Vec<Item> = (0..1_000u32).map(item).collect();
        index = LibraryIndex::build_from_items(&items, &[]);
        assert!(index.estimated_heap_bytes() > start);

        let after_build = index.estimated_heap_bytes();
        let mut extra = LibraryIndex::build_from_items(&items, &[]);
        extra.upsert_item(&item(5_000));
        assert!(extra.estimated_heap_bytes() > after_build);

        // The estimate covers the columns, the bitmaps, and the five permutations.
        assert!(index.estimated_heap_bytes() >= index.columns.estimated_heap_bytes());
        assert!(index.estimated_heap_bytes() >= index.bitmaps.estimated_heap_bytes());
        assert!(
            index.estimated_heap_bytes()
                >= index.columns.estimated_heap_bytes() + index.bitmaps.estimated_heap_bytes()
        );
    }

    fn synthetic_library(count: u32) -> (Vec<Item>, Vec<Folder>) {
        let mut folders = vec![folder(9, None)];
        for id in 1..=8u32 {
            folders.push(folder(id, Some(9)));
        }
        let items = (0..count)
            .map(|id| {
                let mut it = item(id);
                it.folders = vec![FolderId(1 + id % 8)];
                it.kind = match id % 5 {
                    0 => MediaKind::Video,
                    1 => MediaKind::AnimatedImage,
                    _ => MediaKind::Image,
                };
                it.ext = match id % 3 {
                    0 => "png".into(),
                    1 => "jpg".into(),
                    _ => "gif".into(),
                };
                it.rating = ((id * 7) % 6) as u8;
                it.size_bytes = u64::from(id) * 37;
                it.created_at_ms = 1_700_000_000_000 + i64::from(id) * 1_000;
                it.modified_at_ms = 1_700_100_000_000 - i64::from(id);
                it.favourite = id % 97 == 0;
                it.seen = id % 11 == 0;
                it.trashed_at_ms = (id % 1_000 == 0).then_some(1_700_200_000_000);
                it.tags = match id % 4 {
                    0 => vec![tag(1, false)],
                    1 => vec![tag(1, false), tag(2, false)],
                    2 => vec![tag(2, true)],
                    _ => vec![],
                };
                it.palettes = vec![swatch((id % 16) as u8, 1.0)];
                it
            })
            .collect();
        (items, folders)
    }

    /// Filter+sort over a 100k-item library must stay well inside the interaction budget.
    /// Filters are checked against a brute-force oracle over the source items, and the exact
    /// timing is printed for `cargo test -- --nocapture`.
    #[test]
    fn hundred_thousand_items_filter_and_sort_within_budget() {
        let (items, folders) = synthetic_library(100_000);
        let build_start = Instant::now();
        let index = LibraryIndex::build_from_items(&items, &folders);
        let build_ms = build_start.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(index.columns.len(), 100_000);

        let oracle = |predicate: &dyn Fn(&Item) -> bool| -> Vec<u32> {
            let mut out: Vec<u32> = items
                .iter()
                .filter(|it| it.trashed_at_ms.is_none() && predicate(it))
                .map(|it| it.id.0)
                .collect();
            out.sort_unstable();
            out
        };

        type Oracle = Box<dyn Fn(&Item) -> bool>;
        let cases: Vec<(Filter, Oracle)> = vec![
            (
                Filter {
                    folder_id: Some(FolderId(9)),
                    include_subfolders: true,
                    min_rating: Some(4),
                    kinds: vec![MediaKind::Image, MediaKind::Video],
                    ..Filter::default()
                },
                Box::new(|it: &Item| {
                    it.rating >= 4
                        && matches!(it.kind, MediaKind::Image | MediaKind::Video)
                        && !it.folders.is_empty()
                }),
            ),
            (
                Filter {
                    extensions: vec!["png".into()],
                    favourite_only: true,
                    ..Filter::default()
                },
                Box::new(|it: &Item| it.ext == "png" && it.favourite),
            ),
            (
                Filter {
                    tags: vec![TagPredicate::AllOf(vec![TagId(1), TagId(2)])],
                    ..Filter::default()
                },
                Box::new(|it: &Item| {
                    let has =
                        |tag_id: u32| it.tags.iter().any(|t| !t.suggested && t.tag_id.0 == tag_id);
                    has(1) && has(2)
                }),
            ),
            (
                Filter {
                    oklab_bins: vec![3, 11],
                    unseen_only: false,
                    ..Filter::default()
                },
                Box::new(|it: &Item| {
                    it.palettes[0].oklab_bin == 3 || it.palettes[0].oklab_bin == 11
                }),
            ),
            (
                Filter {
                    content_ratings: vec![ContentRating::Safe],
                    min_rating: Some(5),
                    ..Filter::default()
                },
                Box::new(|it: &Item| it.content_rating == ContentRating::Safe && it.rating >= 5),
            ),
        ];

        let mut total_ms = 0.0;
        for (filter, predicate) in &cases {
            let expected = oracle(predicate.as_ref());
            let mut per_query_ms = f64::MAX;
            let mut matched = 0;
            for _ in 0..3 {
                let started = Instant::now();
                let ordered = query(&index, filter.clone(), SortKey::CreatedAt, SortDir::Desc);
                per_query_ms = per_query_ms.min(started.elapsed().as_secs_f64() * 1_000.0);
                matched = ordered.len();
                let mut sorted = ordered;
                sorted.sort_unstable();
                assert_eq!(sorted, expected, "{filter:?}");
            }
            assert_eq!(matched, expected.len());
            assert!(
                per_query_ms < 50.0,
                "filter+sort took {per_query_ms:.2} ms for {filter:?} (budget 50 ms in debug)"
            );
            total_ms += per_query_ms;
        }

        // Full-library ordering (no filter narrowing) also stays inside the budget.
        let started = Instant::now();
        let all = query(&index, Filter::default(), SortKey::Name, SortDir::Asc);
        let full_ms = started.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(all.len(), 99_900);
        assert!(all.windows(2).all(|w| {
            index.columns.name_lower[w[0] as usize] <= index.columns.name_lower[w[1] as usize]
        }));
        assert!(
            full_ms < 50.0,
            "full-library name sort took {full_ms:.2} ms (budget 50 ms in debug)"
        );

        println!(
            "100k build: {build_ms:.1} ms; filter+sort cases: {total_ms:.2} ms total; \
             full-library name sort: {full_ms:.2} ms; index heap: {:.1} MB",
            index.estimated_heap_bytes() as f64 / (1024.0 * 1024.0)
        );
    }

    #[test]
    fn streaming_builder_matches_build_from_items_bit_for_bit() {
        let folders = vec![folder(1, None), folder(2, Some(1)), folder(3, Some(2))];
        let mut items: Vec<Item> = [1u32, 3, 7, 12, 25].into_iter().map(item).collect();
        let tag = |id, suggested| TagAssignment {
            tag_id: TagId(id),
            suggested,
            provenance: Provenance {
                source: "test".into(),
                updated_at_ms: 1,
                confidence_bps: None,
            },
        };
        items[0].folders = vec![FolderId(1), FolderId(3)];
        items[0].tags = vec![tag(1, false), tag(2, true)];
        items[0].palettes = vec![
            ColorSwatch {
                r: 255,
                g: 0,
                b: 0,
                ratio: 0.4,
                oklab_bin: 10,
            },
            ColorSwatch {
                r: 0,
                g: 255,
                b: 0,
                ratio: 0.4,
                oklab_bin: 20,
            },
        ];
        items[1].ext = ".JPEG".into();
        items[1].favourite = true;
        items[1].seen = false;
        items[1].folders = vec![FolderId(2)];
        items[1].tags = vec![tag(1, true), tag(3, false)];
        items[2].trashed_at_ms = Some(999);
        items[2].content_rating = ContentRating::Explicit;
        items[2].kind = MediaKind::Video;
        items[2].rating = 9;
        items[3].name = "CAFÉ".into();
        items[3].palettes = vec![ColorSwatch {
            r: 0,
            g: 0,
            b: 255,
            ratio: 0.9,
            oklab_bin: 5,
        }];

        let expected = LibraryIndex::build_from_items(&items, &folders);

        let mut builder = LibraryIndexBuilder::with_capacity(26);
        for it in &items {
            builder.push_item(&IndexedItemRef::from(it));
            for &fid in &it.folders {
                builder.folder_bitmap_mut(fid).insert(it.id.0);
            }
            for assignment in &it.tags {
                builder
                    .tag_bitmap_mut(assignment.tag_id, assignment.suggested)
                    .insert(it.id.0);
            }
            if let Some(swatch) = it
                .palettes
                .iter()
                .max_by(|a, b| a.ratio.total_cmp(&b.ratio))
            {
                builder.push_dominant_oklab_bin(it.id, swatch.oklab_bin);
            }
        }
        let folder_links: Vec<(FolderId, Option<FolderId>)> =
            folders.iter().map(|f| (f.id, f.parent_id)).collect();
        assert_eq!(builder.item_count(), items.len());
        let streamed = builder.finish(&folder_links);

        assert_eq!(streamed.epoch, expected.epoch);
        assert_eq!(streamed.columns.name_lower, expected.columns.name_lower);
        assert_eq!(
            streamed.columns.created_at_ms,
            expected.columns.created_at_ms
        );
        assert_eq!(
            streamed.columns.modified_at_ms,
            expected.columns.modified_at_ms
        );
        assert_eq!(streamed.columns.size_bytes, expected.columns.size_bytes);
        assert_eq!(streamed.columns.width, expected.columns.width);
        assert_eq!(streamed.columns.height, expected.columns.height);
        assert_eq!(streamed.columns.rating, expected.columns.rating);
        assert_eq!(streamed.columns.kind, expected.columns.kind);
        assert_eq!(
            streamed.columns.content_rating,
            expected.columns.content_rating
        );
        assert_eq!(streamed.columns.favourite, expected.columns.favourite);
        assert_eq!(streamed.columns.seen, expected.columns.seen);
        assert_eq!(streamed.columns.trashed, expected.columns.trashed);

        assert_eq!(streamed.bitmaps.all_active, expected.bitmaps.all_active);
        assert_eq!(streamed.bitmaps.trashed, expected.bitmaps.trashed);
        assert_eq!(streamed.bitmaps.favourites, expected.bitmaps.favourites);
        assert_eq!(streamed.bitmaps.unseen, expected.bitmaps.unseen);
        assert_eq!(
            streamed.bitmaps.by_folder_direct,
            expected.bitmaps.by_folder_direct
        );
        assert_eq!(
            streamed.bitmaps.by_folder_recursive,
            expected.bitmaps.by_folder_recursive
        );
        assert_eq!(streamed.bitmaps.by_tag, expected.bitmaps.by_tag);
        assert_eq!(streamed.bitmaps.tagged, expected.bitmaps.tagged);
        assert_eq!(
            streamed.bitmaps.by_suggested_tag,
            expected.bitmaps.by_suggested_tag
        );
        assert_eq!(streamed.bitmaps.by_kind, expected.bitmaps.by_kind);
        assert_eq!(
            streamed.bitmaps.by_content_rating,
            expected.bitmaps.by_content_rating
        );
        assert_eq!(streamed.bitmaps.by_ext, expected.bitmaps.by_ext);
        assert_eq!(streamed.bitmaps.by_oklab_bin, expected.bitmaps.by_oklab_bin);
        assert_eq!(streamed.bitmaps.by_rating, expected.bitmaps.by_rating);

        assert_eq!(
            streamed.orders.by_created_desc,
            expected.orders.by_created_desc
        );
        assert_eq!(
            streamed.orders.by_modified_desc,
            expected.orders.by_modified_desc
        );
        assert_eq!(streamed.orders.by_size_desc, expected.orders.by_size_desc);
        assert_eq!(
            streamed.orders.by_rating_desc,
            expected.orders.by_rating_desc
        );
        assert_eq!(streamed.orders.by_name_asc, expected.orders.by_name_asc);
    }

    #[test]
    fn untagged_filter_and_tagged_bitmap_match_across_builder_bulk_and_incremental_edits() {
        let mut items: Vec<Item> = (1..=30).map(item).collect();
        for (i, it) in items.iter_mut().enumerate() {
            match i % 5 {
                0 => it.tags = vec![tag(1, false), tag(2, false)],
                1 => it.tags = vec![tag(2, false), tag(3, true)],
                2 => it.tags = vec![tag(3, true)], // suggested-only => untagged
                3 => it.tags = vec![],             // no tags => untagged
                _ => it.tags = vec![tag(4, false)],
            }
            if i % 9 == 0 {
                it.trashed_at_ms = Some(100);
            }
        }
        let folders = vec![folder(1, None)];

        let bulk = LibraryIndex::build_from_items(&items, &folders);

        // Streaming builder using `merge_tag_bitmap` (as phoenixd does).
        let mut builder = LibraryIndexBuilder::with_capacity(32);
        let mut tag_groups: HashMap<(TagId, bool), RoaringBitmap> = HashMap::new();
        for it in &items {
            builder.push_item(&IndexedItemRef::from(it));
            for assignment in &it.tags {
                tag_groups
                    .entry((assignment.tag_id, assignment.suggested))
                    .or_default()
                    .insert(it.id.0);
            }
        }
        for ((tag_id, suggested), bm) in tag_groups {
            builder.merge_tag_bitmap(tag_id, suggested, bm);
        }
        let merged = builder.finish(&[(FolderId(1), None)]);

        let untagged_filter = Filter {
            tags: vec![TagPredicate::Untagged],
            ..Filter::default()
        };
        let untagged_with_trash = Filter {
            include_trashed: true,
            tags: vec![TagPredicate::Untagged],
            ..Filter::default()
        };

        assert_eq!(merged.bitmaps.tagged, bulk.bitmaps.tagged);
        assert_eq!(
            merged.evaluate_filter(&untagged_filter, None).unwrap(),
            bulk.evaluate_filter(&untagged_filter, None).unwrap()
        );
        assert_eq!(
            merged.evaluate_filter(&untagged_with_trash, None).unwrap(),
            bulk.evaluate_filter(&untagged_with_trash, None).unwrap()
        );

        // Incremental edits: add, remove, accept suggestion, update_metadata, drop_tag, upsert.
        let mut live = bulk;
        // Item 3 had only suggested(3); accept it -> now tagged.
        live.apply_change_op(
            &ChangeOp::AcceptSuggestedTag {
                item_id: ItemId(3),
                tag_id: TagId(3),
            },
            &folders,
        );
        items[2].tags = vec![tag(3, false)];
        assert_eq!(
            live.bitmaps.tagged,
            LibraryIndex::build_from_items(&items, &folders)
                .bitmaps
                .tagged
        );

        // Remove tag(4) from item 5 (its only confirmed tag) -> becomes untagged.
        live.apply_change_op(
            &ChangeOp::RemoveTag {
                item_id: ItemId(5),
                tag_id: TagId(4),
            },
            &folders,
        );
        items[4].tags.clear();
        assert_eq!(
            live.evaluate_filter(&untagged_filter, None).unwrap(),
            LibraryIndex::build_from_items(&items, &folders)
                .evaluate_filter(&untagged_filter, None)
                .unwrap()
        );

        // Drop tag(2) globally -> items with only tag(2) become untagged; items with tag(1) stay tagged.
        live.drop_tag(TagId(2));
        for it in &mut items {
            it.tags.retain(|t| t.tag_id != TagId(2));
        }
        let fresh = LibraryIndex::build_from_items(&items, &folders);
        assert_eq!(live.bitmaps.tagged, fresh.bitmaps.tagged);
        assert_eq!(
            live.evaluate_filter(&untagged_filter, None).unwrap(),
            fresh.evaluate_filter(&untagged_filter, None).unwrap()
        );
    }

    #[test]
    fn update_modified_incremental_merge_and_bulk_fallback_match_full_rebuild() {
        let mut items: Vec<Item> = (1..=512).map(item).collect();
        // Seed overlapping timestamps so tie-breaking (ItemId ascending) is heavily exercised.
        for (idx, it) in items.iter_mut().enumerate() {
            it.modified_at_ms = 1_000 + i64::try_from(idx % 17).unwrap() * 100;
        }
        let mut index = LibraryIndex::build_from_items(&items, &[]);

        // 1. Small/medium batch (K * 16 < N): uses zero-reallocation merge path.
        let ptr_before = index.orders.by_modified_desc.as_ptr();
        let cap_before = index.orders.by_modified_desc.capacity();
        let small_batch = vec![
            (ItemId(1), 50_000),                    // moves to very front
            (ItemId(500), 50_000),                  // ties at very front (1 < 500)
            (ItemId(250), -100),                    // moves to very back
            (ItemId(10), 1_500),                    // ties in middle
            (ItemId(10), 1_700),                    // duplicate id in batch: last write wins
            (ItemId(17), items[16].modified_at_ms), // unchanged timestamp
            (ItemId(999_999), 99_999),              // out-of-bounds id: ignored
        ];
        index.update_modified(&small_batch);
        assert_eq!(
            index.orders.by_modified_desc.as_ptr(),
            ptr_before,
            "incremental merge must not reallocate by_modified_desc"
        );
        assert_eq!(index.orders.by_modified_desc.capacity(), cap_before);

        for &(id, ts) in &small_batch {
            if let Some(it) = items.iter_mut().find(|it| it.id == id) {
                it.modified_at_ms = ts;
            }
        }
        let expected = LibraryIndex::build_from_items(&items, &[]);
        assert_eq!(
            index.orders.by_modified_desc,
            expected.orders.by_modified_desc
        );

        // 2. Single-item path with tie, unchanged timestamp, and absent sparse slot (ItemId(0)).
        let len_before = index.orders.by_modified_desc.len();
        index.update_modified(&[(ItemId(0), 123_456)]); // slot 0 exists in columns (sparse gap) but not in order
        assert_eq!(index.orders.by_modified_desc.len(), len_before);
        index.update_modified(&[(ItemId(42), 50_000)]);
        items[41].modified_at_ms = 50_000;
        assert_eq!(
            index.orders.by_modified_desc,
            LibraryIndex::build_from_items(&items, &[])
                .orders
                .by_modified_desc
        );
        index.update_modified(&[(ItemId(42), 50_000)]); // no-op
        assert_eq!(
            index.orders.by_modified_desc,
            LibraryIndex::build_from_items(&items, &[])
                .orders
                .by_modified_desc
        );

        // 3. Batch where all moved items land strictly before or strictly after untouched items.
        let extreme_batch: Vec<(ItemId, i64)> = (1..=10)
            .map(|i| (ItemId(i * 10), i64::MAX - i64::from(i % 3)))
            .chain((1..=10).map(|i| (ItemId(i * 10 + 1), i64::MIN + i64::from(i % 3))))
            .collect();
        index.update_modified(&extreme_batch);
        for &(id, ts) in &extreme_batch {
            items[(id.0 - 1) as usize].modified_at_ms = ts;
        }
        assert_eq!(
            index.orders.by_modified_desc,
            LibraryIndex::build_from_items(&items, &[])
                .orders
                .by_modified_desc
        );

        // 4. Huge bulk edit (K * 16 >= N): exercises full parallel sort fallback.
        let bulk_batch: Vec<(ItemId, i64)> = (1..=128)
            .map(|i| (ItemId(i * 3), 2_000 + i64::from((i * 37) % 11) * 50))
            .collect();
        index.update_modified(&bulk_batch);
        for &(id, ts) in &bulk_batch {
            items[(id.0 - 1) as usize].modified_at_ms = ts;
        }
        assert_eq!(
            index.orders.by_modified_desc,
            LibraryIndex::build_from_items(&items, &[])
                .orders
                .by_modified_desc
        );

        // 5. Empty batch is a no-op.
        let snapshot = index.orders.by_modified_desc.clone();
        index.update_modified(&[]);
        assert_eq!(index.orders.by_modified_desc, snapshot);
    }

    /// Non-empty buckets only: incremental ops and a rebuild may differ in empty entries.
    fn non_empty<K: Copy + Ord>(map: &HashMap<K, RoaringBitmap>) -> Vec<(K, Vec<u32>)> {
        let mut out: Vec<(K, Vec<u32>)> = map
            .iter()
            .filter(|(_, bucket)| !bucket.is_empty())
            .map(|(&key, bucket)| (key, bucket.iter().collect()))
            .collect();
        out.sort_by_key(|(key, _)| *key);
        out
    }

    fn assert_same_index(left: &LibraryIndex, right: &LibraryIndex) {
        assert_eq!(left.epoch, right.epoch);
        assert_eq!(left.columns.rating, right.columns.rating);
        assert_eq!(left.columns.name_lower, right.columns.name_lower);
        assert_eq!(left.columns.favourite, right.columns.favourite);
        assert_eq!(left.columns.trashed, right.columns.trashed);
        let (a, b) = (&left.bitmaps, &right.bitmaps);
        assert_eq!(a.tagged, b.tagged);
        assert_eq!(a.favourites, b.favourites);
        assert_eq!(a.trashed, b.trashed);
        assert_eq!(a.all_active, b.all_active);
        assert_eq!(a.by_rating, b.by_rating);
        assert_eq!(non_empty(&a.by_tag), non_empty(&b.by_tag));
        assert_eq!(
            non_empty(&a.by_suggested_tag),
            non_empty(&b.by_suggested_tag)
        );
        assert_eq!(
            non_empty(&a.by_folder_direct),
            non_empty(&b.by_folder_direct)
        );
        assert_eq!(
            non_empty(&a.by_folder_recursive),
            non_empty(&b.by_folder_recursive)
        );
        assert_eq!(left.orders.by_rating_desc, right.orders.by_rating_desc);
        assert_eq!(left.orders.by_name_asc, right.orders.by_name_asc);
        assert_eq!(left.orders.by_created_desc, right.orders.by_created_desc);
        assert_eq!(left.orders.by_folder_manual, right.orders.by_folder_manual);
    }

    #[test]
    fn single_rewrites_move_both_ways_through_ties_and_trash() {
        let mut rows: Vec<_> = (0..64).map(item).collect();
        let mut index = LibraryIndex::build_from_items(&rows, &[]);
        for (name, rating, trash) in [
            ("zz", 0, true),
            ("", 9, false),
            ("ITEM 0032", 3, false),
            ("item 0032", 3, false),
        ] {
            let row = &mut rows[15];
            row.name = name.into();
            row.rating = rating;
            row.trashed_at_ms = trash.then_some(1);
            let epoch = index.epoch;
            index.rewrite_items(&[(row, Some(&[]))]);
            let mut expected = LibraryIndex::build_from_items(&rows, &[]);
            expected.epoch = epoch + 1;
            assert_same_index(&index, &expected);
            assert_eq!(
                index.orders.by_modified_desc,
                expected.orders.by_modified_desc
            );
        }
    }

    #[test]
    fn small_rewrite_runs_match_rebuild_with_repeated_and_new_ids() {
        let mut rows: Vec<_> = (0..5000).map(item).collect();
        let mut index = LibraryIndex::build_from_items(&rows, &[]);
        for count in [32, 256] {
            let mut changes = Vec::new();
            for i in 0..count {
                let id = (i * 7919) % 5000;
                let row = &mut rows[id];
                row.name = format!("item {:04}", i % 5);
                row.rating = (i % 3) as u8;
                row.modified_at_ms = (i % 9) as i64;
                changes.push(row.clone());
            }
            rows[0].name = "zz".into();
            rows[0].rating = 5;
            changes.push(rows[0].clone());
            let mut new = item(rows.len() as u32);
            new.modified_at_ms = 0;
            new.name = "ITEM 0001".into();
            changes.push(new.clone());
            rows.push(new);
            let edits: Vec<_> = changes
                .iter()
                .map(|row| (row, Some(row.tags.as_slice())))
                .collect();
            let epoch = index.epoch;
            index.rewrite_items(&edits);
            let mut expected = LibraryIndex::build_from_items(&rows, &[]);
            expected.epoch = epoch + 1;
            assert_same_index(&index, &expected);
            assert_eq!(
                index.orders.by_modified_desc,
                expected.orders.by_modified_desc
            );
            assert_eq!(index.orders.by_size_desc, expected.orders.by_size_desc);
        }
    }

    #[test]
    fn rewrites_match_sequential_edits_and_a_rebuild() {
        let folders = [folder(1, None), folder(2, Some(1))];
        let mut rows: Vec<_> = (1..=6).map(item).collect();
        rows[0].folders.push(FolderId(2));
        rows[1].folders.push(FolderId(2));
        rows[1].tags.push(tag(1, true));
        let mut batch = LibraryIndex::build_from_items(&rows, &folders);
        let mut sequential = LibraryIndex::build_from_items(&rows, &folders);
        for index in [&mut batch, &mut sequential] {
            index.set_folder_manual_order(FolderId(1), vec![2, 1]);
        }
        let epoch = batch.epoch;
        batch.rewrite_items(&[]);
        assert_eq!(batch.epoch, epoch);

        let mut leave = rows[1].clone();
        leave.folders.clear();
        leave.tags = vec![tag(1, false)];
        let mut patch = leave.clone();
        patch.tags = vec![tag(2, true)];
        patch.name = "TIE".into();
        patch.rating = 5;
        patch.modified_at_ms = 42;
        patch.trashed_at_ms = Some(42);
        let mut join = rows[2].clone();
        join.folders.push(FolderId(2));
        join.name = "tie".into();
        join.rating = 5;
        join.modified_at_ms = 42;
        join.size_bytes = 7;
        join.created_at_ms = 7;
        let mut rejoin = patch.clone();
        rejoin.folders.push(FolderId(2));
        rejoin.trashed_at_ms = None;
        let mut trash = rows[3].clone();
        trash.name = "Tie".into();
        trash.seen = false;
        trash.favourite = true;
        trash.trashed_at_ms = Some(42);
        trash.modified_at_ms = 42;
        let mut new = item(9);
        new.size_bytes = 7;
        new.created_at_ms = 7;
        let edits = [
            (&leave, None),
            (&patch, Some(leave.tags.as_slice())),
            (&join, None),
            (&rejoin, None),
            (&trash, Some(rows[3].tags.as_slice())),
            (&rows[4], Some(rows[4].tags.as_slice())),
            (&new, Some(new.tags.as_slice())),
        ];
        batch.rewrite_items(&edits);
        assert_eq!(batch.epoch, epoch + 1);
        for (row, before) in edits {
            match before {
                Some(tags) => sequential.update_metadata(row, tags),
                None => sequential.upsert_item(row),
            }
        }
        rows[1] = rejoin;
        rows[2] = join;
        rows[3] = trash;
        rows.push(new);
        let mut rebuilt = LibraryIndex::build_from_items(&rows, &folders);
        rebuilt.set_folder_manual_order(FolderId(1), vec![1, 3, 2]);
        for mut expected in [sequential, rebuilt] {
            expected.epoch = batch.epoch;
            assert_same_index(&batch, &expected);
            assert_eq!(
                batch.columns.modified_at_ms,
                expected.columns.modified_at_ms
            );
            assert_eq!(batch.columns.seen, expected.columns.seen);
            assert_eq!(batch.bitmaps.unseen, expected.bitmaps.unseen);
            assert_eq!(
                batch.orders.by_modified_desc,
                expected.orders.by_modified_desc
            );
            assert_eq!(batch.orders.by_size_desc, expected.orders.by_size_desc);
        }
    }

    #[test]
    fn a_batch_matches_one_op_at_a_time_and_a_rebuild() {
        // 1 > 2 > 3, and 4 on its own.
        let folders = vec![
            folder(1, None),
            folder(2, Some(1)),
            folder(3, Some(2)),
            folder(4, None),
        ];
        let tag = |id: u32, suggested: bool| TagAssignment {
            tag_id: TagId(id),
            suggested,
            provenance: Provenance {
                source: "t".into(),
                updated_at_ms: 1,
                confidence_bps: None,
            },
        };
        let items: Vec<Item> = (0..80)
            .map(|id| {
                let mut it = item(id);
                it.name = format!("n{:02}", (id * 37) % 50);
                it.folders = match id % 5 {
                    0 => vec![FolderId(1)],
                    1 => vec![FolderId(3)],
                    2 => vec![FolderId(2), FolderId(4)],
                    3 => vec![FolderId(4)],
                    _ => vec![],
                };
                it.tags = match id % 4 {
                    0 => vec![tag(1, false), tag(2, true)],
                    1 => vec![tag(2, false)],
                    2 => vec![tag(3, true)],
                    _ => vec![],
                };
                it
            })
            .collect();
        let provenance = Provenance {
            source: "t".into(),
            updated_at_ms: 2,
            confidence_bps: None,
        };

        // Deterministic op mix with many repeats on the same items, so later ops depend on
        // earlier ones in the batch (tag removed then re-added, item moved out and back, ...).
        let mut seed = 0x9e37_79b9_u64;
        let mut next = |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound) as u32
        };
        let mut ops = Vec::new();
        for _ in 0..600 {
            let item_id = ItemId(next(24) * 3 % 80);
            let folder_id = FolderId(1 + next(4));
            let tag_id = TagId(1 + next(4));
            ops.push(match next(11) {
                0 => ChangeOp::SetRating {
                    item_id,
                    rating: next(6) as u8,
                },
                1 => ChangeOp::RenameItem {
                    item_id,
                    name: format!("N{:02}", next(30)),
                },
                2 | 3 => ChangeOp::AddTag {
                    item_id,
                    tag_id,
                    suggested: next(3) == 0,
                    provenance: provenance.clone(),
                },
                4 | 5 => ChangeOp::RemoveTag { item_id, tag_id },
                6 => ChangeOp::AcceptSuggestedTag { item_id, tag_id },
                7 => ChangeOp::AddToFolder { item_id, folder_id },
                8 | 9 => ChangeOp::RemoveFromFolder { item_id, folder_id },
                _ => ChangeOp::SetFavourite {
                    item_id,
                    favourite: next(2) == 0,
                },
            });
        }

        let build = || {
            let mut index = LibraryIndex::build_from_items(&items, &folders);
            index.set_folder_manual_order(FolderId(1), vec![30, 0, 15]);
            index.set_folder_manual_order(FolderId(3), vec![]);
            index
        };
        let mut batched = build();
        let mut one_by_one = build();
        for chunk in ops.chunks(97) {
            batched.apply_change_ops(chunk, &folders);
        }
        for op in &ops {
            one_by_one.apply_change_op(op, &folders);
        }
        assert_same_index(&batched, &one_by_one);

        // The deferred work lands on exactly what a from-scratch derivation gives.
        let mut rebuilt = build();
        rebuilt.apply_change_ops(&ops, &folders);
        assert_same_index(&rebuilt, &batched);
        let mut derived_tagged = RoaringBitmap::new();
        for bucket in rebuilt.bitmaps.by_tag.values() {
            derived_tagged |= bucket;
        }
        assert_eq!(rebuilt.bitmaps.tagged, derived_tagged);
        let recursive = non_empty(&rebuilt.bitmaps.by_folder_recursive);
        rebuilt.bitmaps.rebuild_recursive_folders(&folders);
        assert_eq!(non_empty(&rebuilt.bitmaps.by_folder_recursive), recursive);
        let (ratings, names) = (
            rebuilt.orders.by_rating_desc.clone(),
            rebuilt.orders.by_name_asc.clone(),
        );
        rebuilt.rebuild_orders();
        assert_eq!(rebuilt.orders.by_rating_desc, ratings);
        assert_eq!(rebuilt.orders.by_name_asc, names);
    }

    #[test]
    fn resort_ids_inserts_touched_ids_missing_from_the_order() {
        let values = [5u8, 1, 4, 4, 0, 3];
        let mut order = vec![0, 2, 3, 1, 4];
        let touched: RoaringBitmap = [2u32, 4, 5].into_iter().collect();
        resort_ids(&mut order, &touched, |a, b| desc_value_order(&values, a, b));
        assert_eq!(order, vec![0, 2, 3, 5, 1, 4]);
    }

    #[test]
    fn patch_metadata_batch_matches_full_rebuild_for_scalars_tags_and_folders() {
        let folders = vec![
            folder(1, None),
            folder(2, Some(1)),
            folder(3, Some(1)),
            folder(4, None),
        ];
        let mut items: Vec<Item> = (1..=4).map(item).collect();
        items[0].name = "delta".into();
        items[0].folders = vec![FolderId(2)];
        items[0].tags = vec![tag(1, false), tag(2, true)];
        items[1].name = "alpha".into();
        items[1].folders = vec![FolderId(2), FolderId(3)];
        items[1].tags = vec![tag(1, false)];
        items[2].name = "charlie".into();
        items[2].folders = vec![FolderId(4)];
        items[3].name = "bravo".into();

        let mut patched = LibraryIndex::build_from_items(&items, &folders);
        patched.set_folder_manual_order(FolderId(1), vec![1, 2]);
        patched.set_folder_manual_order(FolderId(4), vec![3]);
        let start_epoch = patched.epoch;

        let prev_tags_1 = items[0].tags.clone();
        let next_tags_1 = vec![tag(2, false), tag(3, false)];
        let prev_folders_1 = items[0].folders.clone();
        let next_folders_1 = vec![FolderId(3)];

        let prev_tags_2 = items[1].tags.clone();
        let next_tags_2: Vec<TagAssignment> = Vec::new();
        let prev_folders_2 = items[1].folders.clone();
        let next_folders_2 = vec![FolderId(4)];

        let prev_folders_3 = items[2].folders.clone();
        let next_folders_3: Vec<FolderId> = Vec::new();

        let unknown = patched.patch_metadata_batch(&[
            ItemMetadataPatch {
                id: ItemId(1),
                modified_at_ms: 9_000,
                name: Some("Zeta"),
                rating: Some(5),
                favourite: Some(true),
                seen: Some(true),
                trashed: Some(false),
                tags: Some((&prev_tags_1, &next_tags_1)),
                folders: Some((&prev_folders_1, &next_folders_1)),
            },
            ItemMetadataPatch {
                id: ItemId(2),
                modified_at_ms: 9_000,
                name: None,
                rating: Some(3),
                favourite: None,
                seen: Some(true),
                trashed: Some(true),
                tags: Some((&prev_tags_2, &next_tags_2)),
                folders: Some((&prev_folders_2, &next_folders_2)),
            },
            ItemMetadataPatch {
                id: ItemId(3),
                modified_at_ms: 9_000,
                name: None,
                rating: None,
                favourite: Some(true),
                seen: None,
                trashed: None,
                tags: None,
                folders: Some((&prev_folders_3, &next_folders_3)),
            },
            ItemMetadataPatch {
                id: ItemId(99),
                modified_at_ms: 9_000,
                name: None,
                rating: None,
                favourite: None,
                seen: None,
                trashed: None,
                tags: None,
                folders: None,
            },
        ]);
        assert_eq!(unknown, vec![ItemId(99)]);
        assert_eq!(patched.epoch, start_epoch + 1);

        // Apply the same edits to the reference items and compare against a fresh build.
        items[0].modified_at_ms = 9_000;
        items[0].name = "Zeta".into();
        items[0].rating = 5;
        items[0].favourite = true;
        items[0].seen = true;
        items[0].trashed_at_ms = None;
        items[0].tags = next_tags_1;
        items[0].folders = next_folders_1;

        items[1].modified_at_ms = 9_000;
        items[1].rating = 3;
        items[1].seen = true;
        items[1].trashed_at_ms = Some(9_000);
        items[1].tags = next_tags_2;
        items[1].folders = next_folders_2;

        items[2].modified_at_ms = 9_000;
        items[2].favourite = true;
        items[2].folders = next_folders_3;

        let mut expected = LibraryIndex::build_from_items(&items, &folders);
        // Item 1 stayed in ancestor FolderId(1) (moved from child 2 to sibling child 3);
        // item 2 moved out of FolderId(1) into FolderId(4); item 3 left FolderId(4).
        expected.set_folder_manual_order(FolderId(1), vec![1]);
        expected.set_folder_manual_order(FolderId(4), vec![2]);
        expected.epoch = patched.epoch;
        assert_same_index(&patched, &expected);
    }

    #[test]
    fn hierarchical_tag_predicates_and_incremental_updates_match_rebuild() {
        let mk_tag = |id: u32, name: &str, parent: Option<u32>| phoenix_core::Tag {
            id: TagId(id),
            name: name.into(),
            group_id: None,
            parent_id: parent.map(TagId),
        };
        let confirmed = |tag_id: u32| tag(tag_id, false);
        let suggested = |tag_id: u32| tag(tag_id, true);
        // lighting(1) -> studio(2) -> rim(3), lighting(1) -> natural(4), unrelated(5)
        let tags = vec![
            mk_tag(1, "lighting", None),
            mk_tag(2, "studio", Some(1)),
            mk_tag(3, "rim", Some(2)),
            mk_tag(4, "natural", Some(1)),
            mk_tag(5, "unrelated", None),
        ];

        let mut i1 = item(1);
        i1.tags = vec![confirmed(1)]; // direct lighting
        let mut i2 = item(2);
        i2.tags = vec![confirmed(3)]; // deep descendant rim
        let mut i3 = item(3);
        i3.tags = vec![confirmed(4)]; // child natural
        let mut i4 = item(4);
        i4.tags = vec![confirmed(5)]; // unrelated
        let mut i5 = item(5);
        i5.tags = vec![suggested(3)]; // suggested only — must not match confirmed recursive

        let mut index = LibraryIndex::build_from_items_with_tags(
            &[i1.clone(), i2.clone(), i3.clone(), i4.clone(), i5.clone()],
            &[],
            &tags,
        );

        let eval = |idx: &LibraryIndex, preds: Vec<TagPredicate>| -> Vec<u32> {
            idx.evaluate_filter(
                &Filter {
                    tags: preds,
                    ..Filter::default()
                },
                None,
            )
            .unwrap()
            .iter()
            .collect()
        };

        // Recursive Has / Not / AnyOf / AllOf vs Exact
        assert_eq!(
            eval(&index, vec![TagPredicate::Has(TagId(1))]),
            vec![1, 2, 3]
        );
        assert_eq!(eval(&index, vec![TagPredicate::Has(TagId(2))]), vec![2]);
        assert_eq!(
            eval(&index, vec![TagPredicate::HasExact(TagId(1))]),
            vec![1]
        );
        assert_eq!(
            eval(&index, vec![TagPredicate::HasExact(TagId(2))]),
            Vec::<u32>::new()
        );
        assert_eq!(eval(&index, vec![TagPredicate::Not(TagId(1))]), vec![4, 5]);
        assert_eq!(
            eval(&index, vec![TagPredicate::NotExact(TagId(1))]),
            vec![2, 3, 4, 5]
        );
        assert_eq!(
            eval(&index, vec![TagPredicate::AnyOf(vec![TagId(2), TagId(5)])]),
            vec![2, 4]
        );
        assert_eq!(
            eval(&index, vec![TagPredicate::AllOf(vec![TagId(1), TagId(2)])]),
            vec![2]
        );

        // Incremental confirmed add propagates up to all ancestors.
        index.bitmaps.add_tag(ItemId(4), TagId(3), false);
        assert_eq!(
            eval(&index, vec![TagPredicate::Has(TagId(1))]),
            vec![1, 2, 3, 4]
        );
        assert_eq!(eval(&index, vec![TagPredicate::Has(TagId(2))]), vec![2, 4]);

        // Adding a sibling child tag and removing one keeps ancestor membership intact.
        index.bitmaps.add_tag(ItemId(4), TagId(4), false);
        index.bitmaps.remove_tag(ItemId(4), TagId(3));
        assert_eq!(eval(&index, vec![TagPredicate::Has(TagId(2))]), vec![2]);
        assert_eq!(
            eval(&index, vec![TagPredicate::Has(TagId(1))]),
            vec![1, 2, 3, 4]
        );

        // Removing the second child tag clears ancestor membership.
        index.bitmaps.remove_tag(ItemId(4), TagId(4));
        assert_eq!(
            eval(&index, vec![TagPredicate::Has(TagId(1))]),
            vec![1, 2, 3]
        );

        // Dropping an intermediate tag (`studio(2)`) promotes `rim(3)` under `lighting(1)`.
        index.bitmaps.drop_tag(TagId(2));
        assert_eq!(
            eval(&index, vec![TagPredicate::Has(TagId(1))]),
            vec![1, 2, 3]
        );
        assert_eq!(
            eval(&index, vec![TagPredicate::Has(TagId(2))]),
            Vec::<u32>::new()
        );

        // Cycle safety in rebuild_recursive_tags: 10 <-> 11 collapses cleanly.
        let cyclic_tags = vec![mk_tag(10, "a", Some(11)), mk_tag(11, "b", Some(10))];
        let mut a = item(10);
        a.tags = vec![confirmed(10)];
        let mut b = item(11);
        b.tags = vec![confirmed(11)];
        let cyclic = LibraryIndex::build_from_items_with_tags(&[a, b], &[], &cyclic_tags);
        assert_eq!(
            eval(&cyclic, vec![TagPredicate::Has(TagId(10))]),
            vec![10, 11]
        );
        assert_eq!(
            eval(&cyclic, vec![TagPredicate::Has(TagId(11))]),
            vec![10, 11]
        );
    }
}
