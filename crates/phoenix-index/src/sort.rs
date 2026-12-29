//! Presorted permutation arrays (`Vec<u32>`) for fast sort switches over 2M+ items (D4).
//!
//! The five global permutations are rebuilt from a [`ColumnStore`] with rayon parallel sorts and a
//! deterministic `ItemId` tie-break. When only a small slice of the library matches a filter,
//! [`PresortedOrders::materialize_sorted_fast`] sorts that slice directly (`O(K log K)`) from the
//! columns instead of filtering a full permutation (`O(N)`); both paths produce identical orders.

use std::cmp::Ordering;
use std::collections::HashMap;

use phoenix_core::{FolderId, SortDir, SortKey};
use rayon::prelude::*;
use roaring::RoaringBitmap;

use crate::columns::ColumnStore;

/// A match set below `order_len / FAST_PATH_RATIO` is sorted directly instead of filtered.
const FAST_PATH_RATIO: u64 = 32;

#[derive(Debug, Default)]
pub struct PresortedOrders {
    pub by_created_desc: Vec<u32>,
    pub by_modified_desc: Vec<u32>,
    pub by_size_desc: Vec<u32>,
    pub by_rating_desc: Vec<u32>,
    pub by_name_asc: Vec<u32>,
    /// Optional per-folder manual item order (`folder_id -> ordered item ids`).
    pub by_folder_manual: HashMap<FolderId, Vec<u32>>,
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[inline]
fn random_cmp(seed: u64, a: u32, b: u32) -> Ordering {
    splitmix64(seed ^ u64::from(a))
        .cmp(&splitmix64(seed ^ u64::from(b)))
        .then_with(|| a.cmp(&b))
}

/// Descending by `values`, ascending by `ItemId` on ties.
fn desc_value_cmp<T: Ord>(values: &[T], a: u32, b: u32) -> Ordering {
    values
        .get(b as usize)
        .cmp(&values.get(a as usize))
        .then_with(|| a.cmp(&b))
}

/// Ascending by normalized name, ascending by `ItemId` on ties.
fn name_cmp(names: &[String], a: u32, b: u32) -> Ordering {
    names
        .get(a as usize)
        .map(String::as_str)
        .unwrap_or("")
        .cmp(names.get(b as usize).map(String::as_str).unwrap_or(""))
        .then_with(|| a.cmp(&b))
}

/// Whether the requested direction is the opposite of a permutation's native direction.
fn needs_reverse(sort_key: SortKey, sort_dir: SortDir) -> bool {
    match sort_key {
        SortKey::Name | SortKey::ManualFolderOrder => matches!(sort_dir, SortDir::Desc),
        SortKey::CreatedAt | SortKey::ModifiedAt | SortKey::SizeBytes | SortKey::Rating => {
            matches!(sort_dir, SortDir::Asc)
        }
        SortKey::Random(_) => false,
    }
}

fn filter_order(order: &[u32], matched: &RoaringBitmap, reverse: bool) -> Vec<u32> {
    if order.is_empty() {
        let mut out = Vec::with_capacity(matched.len() as usize);
        out.extend(matched.iter());
        if reverse {
            out.reverse();
        }
        return out;
    }
    let cap = matched.len().min(order.len() as u64) as usize;
    let mut out = Vec::with_capacity(cap);
    if reverse {
        out.extend(
            order
                .iter()
                .rev()
                .copied()
                .filter(|id| matched.contains(*id)),
        );
    } else {
        out.extend(order.iter().copied().filter(|id| matched.contains(*id)));
    }
    out
}

/// Collects the matched ids that exist in `columns` and sorts them in parallel with `cmp`.
fn subset_sorted<F>(matched: &RoaringBitmap, limit: u32, cmp: F) -> Vec<u32>
where
    F: Fn(u32, u32) -> Ordering + Sync,
{
    let mut ids = Vec::with_capacity(matched.len() as usize);
    ids.extend(matched.iter().filter(|&id| id < limit));
    ids.par_sort_unstable_by(|&a, &b| cmp(a, b));
    ids
}

impl PresortedOrders {
    /// Rebuilds all five global permutations from `columns` for the ids in `active_and_trashed`.
    ///
    /// Ids outside `0..columns.len()` are ignored so a stale or foreign bitmap cannot index out of
    /// bounds. Every permutation uses `ItemId` ascending as its tie-break, and rayon's stable
    /// result for a total order makes the output deterministic.
    pub fn rebuild_from_columns(
        &mut self,
        columns: &ColumnStore,
        active_and_trashed: &RoaringBitmap,
    ) {
        let limit = u32::try_from(columns.len()).unwrap_or(u32::MAX);
        let ids: Vec<u32> = active_and_trashed.iter().filter(|&id| id < limit).collect();

        let created = columns.created_at_ms.as_slice();
        let modified = columns.modified_at_ms.as_slice();
        let sizes = columns.size_bytes.as_slice();
        let ratings = columns.rating.as_slice();
        let names = columns.name_lower.as_slice();

        let mut by_created = ids.clone();
        by_created.par_sort_unstable_by(|&a, &b| desc_value_cmp(created, a, b));

        let mut by_modified = ids.clone();
        by_modified.par_sort_unstable_by(|&a, &b| desc_value_cmp(modified, a, b));

        let mut by_size = ids.clone();
        by_size.par_sort_unstable_by(|&a, &b| desc_value_cmp(sizes, a, b));

        let mut by_rating = ids.clone();
        by_rating.par_sort_unstable_by(|&a, &b| desc_value_cmp(ratings, a, b));

        let mut by_name = ids;
        by_name.par_sort_unstable_by(|&a, &b| name_cmp(names, a, b));

        self.by_created_desc = by_created;
        self.by_modified_desc = by_modified;
        self.by_size_desc = by_size;
        self.by_rating_desc = by_rating;
        self.by_name_asc = by_name;
    }

    /// Stores the manual order for `folder_id`, dropping duplicate ids (first occurrence wins) so
    /// materializing the order cannot emit an item twice.
    pub fn set_folder_manual_order(&mut self, folder_id: FolderId, ordered_ids: Vec<u32>) {
        let mut seen = RoaringBitmap::new();
        let deduped: Vec<u32> = ordered_ids
            .into_iter()
            .filter(|&id| seen.insert(id))
            .collect();
        self.by_folder_manual.insert(folder_id, deduped);
    }

    /// Materializes `matched` in the requested order by filtering a full permutation.
    ///
    /// Signature is frozen for existing callers; see
    /// [`PresortedOrders::materialize_sorted_fast`] for a subset sort that does not scan the whole
    /// permutation.
    pub fn materialize_sorted(
        &self,
        matched: &RoaringBitmap,
        sort_key: SortKey,
        sort_dir: SortDir,
        active_folder: Option<FolderId>,
    ) -> Vec<u32> {
        let reverse = needs_reverse(sort_key, sort_dir);
        match sort_key {
            SortKey::CreatedAt => filter_order(&self.by_created_desc, matched, reverse),
            SortKey::ModifiedAt => filter_order(&self.by_modified_desc, matched, reverse),
            SortKey::SizeBytes => filter_order(&self.by_size_desc, matched, reverse),
            SortKey::Rating => filter_order(&self.by_rating_desc, matched, reverse),
            SortKey::Name => filter_order(&self.by_name_asc, matched, reverse),
            SortKey::Random(seed) => {
                let mut ids = Vec::with_capacity(matched.len() as usize);
                ids.extend(matched.iter());
                ids.par_sort_unstable_by(|&a, &b| random_cmp(seed, a, b));
                ids
            }
            SortKey::ManualFolderOrder => self.manual_order(matched, active_folder, reverse),
        }
    }

    /// Materializes `matched` by sorting only those ids from `columns` (`O(K log K)`).
    ///
    /// The result matches [`PresortedOrders::materialize_sorted`] exactly when the permutations were
    /// rebuilt from the same `columns`; for the key-based sorts, ids at or past `columns.len()`
    /// are dropped because their sort keys are unknown. `ManualFolderOrder` keeps the per-folder
    /// list scan, which is proportional to that folder's order rather than to the whole library.
    pub fn materialize_sorted_fast(
        &self,
        matched: &RoaringBitmap,
        columns: &ColumnStore,
        sort_key: SortKey,
        sort_dir: SortDir,
        active_folder: Option<FolderId>,
    ) -> Vec<u32> {
        let limit = u32::try_from(columns.len()).unwrap_or(u32::MAX);
        let mut out: Vec<u32> = match sort_key {
            SortKey::CreatedAt => subset_sorted(matched, limit, |a, b| {
                desc_value_cmp(columns.created_at_ms.as_slice(), a, b)
            }),
            SortKey::ModifiedAt => subset_sorted(matched, limit, |a, b| {
                desc_value_cmp(columns.modified_at_ms.as_slice(), a, b)
            }),
            SortKey::SizeBytes => subset_sorted(matched, limit, |a, b| {
                desc_value_cmp(columns.size_bytes.as_slice(), a, b)
            }),
            SortKey::Rating => subset_sorted(matched, limit, |a, b| {
                desc_value_cmp(columns.rating.as_slice(), a, b)
            }),
            SortKey::Name => subset_sorted(matched, limit, |a, b| {
                name_cmp(columns.name_lower.as_slice(), a, b)
            }),
            SortKey::Random(seed) => {
                let mut ids = Vec::with_capacity(matched.len() as usize);
                ids.extend(matched.iter());
                ids.par_sort_unstable_by(|&a, &b| random_cmp(seed, a, b));
                ids
            }
            SortKey::ManualFolderOrder => {
                return self.manual_order(
                    matched,
                    active_folder,
                    needs_reverse(sort_key, sort_dir),
                );
            }
        };

        if needs_reverse(sort_key, sort_dir) {
            out.reverse();
        }
        out
    }

    /// Picks [`PresortedOrders::materialize_sorted_fast`] when the match set is a small share of
    /// the library (under `1/FAST_PATH_RATIO`), and the permutation scan otherwise.
    pub fn materialize_sorted_with_columns(
        &self,
        matched: &RoaringBitmap,
        columns: &ColumnStore,
        sort_key: SortKey,
        sort_dir: SortDir,
        active_folder: Option<FolderId>,
    ) -> Vec<u32> {
        if self.prefers_subset_sort(matched, sort_key) {
            self.materialize_sorted_fast(matched, columns, sort_key, sort_dir, active_folder)
        } else {
            self.materialize_sorted(matched, sort_key, sort_dir, active_folder)
        }
    }

    fn prefers_subset_sort(&self, matched: &RoaringBitmap, sort_key: SortKey) -> bool {
        let total = self.order_len(sort_key);
        total == 0 || matched.len().saturating_mul(FAST_PATH_RATIO) < total as u64
    }

    fn order_len(&self, sort_key: SortKey) -> usize {
        match sort_key {
            SortKey::CreatedAt => self.by_created_desc.len(),
            SortKey::ModifiedAt => self.by_modified_desc.len(),
            SortKey::SizeBytes => self.by_size_desc.len(),
            SortKey::Rating => self.by_rating_desc.len(),
            SortKey::Name => self.by_name_asc.len(),
            SortKey::Random(_) | SortKey::ManualFolderOrder => [
                self.by_created_desc.len(),
                self.by_modified_desc.len(),
                self.by_size_desc.len(),
                self.by_rating_desc.len(),
                self.by_name_asc.len(),
            ]
            .into_iter()
            .max()
            .unwrap_or(0),
        }
    }

    fn manual_order(
        &self,
        matched: &RoaringBitmap,
        active_folder: Option<FolderId>,
        reverse: bool,
    ) -> Vec<u32> {
        active_folder
            .and_then(|fid| self.by_folder_manual.get(&fid))
            .map(|order| filter_order(order, matched, reverse))
            .unwrap_or_else(|| {
                let mut out = Vec::with_capacity(matched.len() as usize);
                out.extend(matched.iter());
                if reverse {
                    out.reverse();
                }
                out
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATED: [i64; 8] = [50, 10, 50, 30, 90, 10, 70, 20];
    const MODIFIED: [i64; 8] = [5, 5, 3, 9, 1, 5, 3, 3];
    const SIZE: [u64; 8] = [100, 200, 100, 400, 300, 200, 0, 400];
    const RATING: [u8; 8] = [3, 5, 0, 5, 3, 3, 5, 0];
    const NAMES: [&str; 8] = [
        "beta", "alpha", "Alpha", "gamma", "alpha", "Beta", "", "delta",
    ];

    fn sample() -> (ColumnStore, RoaringBitmap) {
        let columns = ColumnStore {
            name_lower: NAMES.iter().map(|name| (*name).to_string()).collect(),
            created_at_ms: CREATED.to_vec(),
            modified_at_ms: MODIFIED.to_vec(),
            size_bytes: SIZE.to_vec(),
            rating: RATING.to_vec(),
            ..ColumnStore::default()
        };
        let mut all = RoaringBitmap::new();
        all.insert_range(0..8);
        (columns, all)
    }

    fn rebuilt(columns: &ColumnStore, all: &RoaringBitmap) -> PresortedOrders {
        let mut orders = PresortedOrders::default();
        orders.rebuild_from_columns(columns, all);
        orders
    }

    fn bitmap(ids: &[u32]) -> RoaringBitmap {
        ids.iter().copied().collect()
    }

    fn keys() -> Vec<SortKey> {
        vec![
            SortKey::CreatedAt,
            SortKey::ModifiedAt,
            SortKey::Name,
            SortKey::SizeBytes,
            SortKey::Rating,
            SortKey::Random(7),
            SortKey::ManualFolderOrder,
        ]
    }

    #[test]
    fn rebuild_sorts_every_permutation_with_item_id_ties() {
        let (columns, all) = sample();
        let orders = rebuilt(&columns, &all);

        assert_eq!(orders.by_created_desc, vec![4, 6, 0, 2, 3, 7, 1, 5]);
        assert_eq!(orders.by_modified_desc, vec![3, 0, 1, 5, 2, 6, 7, 4]);
        assert_eq!(orders.by_size_desc, vec![3, 7, 4, 1, 5, 0, 2, 6]);
        assert_eq!(orders.by_rating_desc, vec![1, 3, 6, 0, 4, 5, 2, 7]);
        assert_eq!(orders.by_name_asc, vec![6, 2, 5, 1, 4, 0, 7, 3]);
    }

    #[test]
    fn rebuild_is_deterministic_and_ignores_ids_outside_columns() {
        let (columns, _) = sample();
        let ids = bitmap(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 100]);
        let first = rebuilt(&columns, &ids);
        let second = rebuilt(&columns, &ids);

        assert_eq!(first.by_created_desc, second.by_created_desc);
        assert_eq!(first.by_name_asc, second.by_name_asc);
        assert_eq!(first.by_created_desc.len(), 8);
        assert!(first.by_name_asc.iter().all(|id| *id < 8));
    }

    #[test]
    fn rebuild_from_empty_bitmap_clears_permutations() {
        let (columns, _) = sample();
        let mut orders = rebuilt(&columns, &bitmap(&[0, 2, 4]));
        assert_eq!(orders.by_size_desc.len(), 3);

        orders.rebuild_from_columns(&columns, &RoaringBitmap::new());
        assert!(orders.by_created_desc.is_empty());
        assert!(orders.by_modified_desc.is_empty());
        assert!(orders.by_size_desc.is_empty());
        assert!(orders.by_rating_desc.is_empty());
        assert!(orders.by_name_asc.is_empty());
    }

    #[test]
    fn materializes_all_keys_in_both_directions() {
        let (columns, all) = sample();
        let mut orders = rebuilt(&columns, &all);
        orders.set_folder_manual_order(FolderId(1), vec![3, 0, 7, 5, 1, 2, 6, 4]);
        let folder = Some(FolderId(1));

        let expected: [(SortKey, Vec<u32>, Vec<u32>); 6] = [
            (
                SortKey::CreatedAt,
                vec![5, 1, 7, 3, 2, 0, 6, 4],
                vec![4, 6, 0, 2, 3, 7, 1, 5],
            ),
            (
                SortKey::ModifiedAt,
                vec![4, 7, 6, 2, 5, 1, 0, 3],
                vec![3, 0, 1, 5, 2, 6, 7, 4],
            ),
            (
                SortKey::Name,
                vec![6, 2, 5, 1, 4, 0, 7, 3],
                vec![3, 7, 0, 4, 1, 5, 2, 6],
            ),
            (
                SortKey::SizeBytes,
                vec![6, 2, 0, 5, 1, 4, 7, 3],
                vec![3, 7, 4, 1, 5, 0, 2, 6],
            ),
            (
                SortKey::Rating,
                vec![7, 2, 5, 4, 0, 6, 3, 1],
                vec![1, 3, 6, 0, 4, 5, 2, 7],
            ),
            (
                SortKey::ManualFolderOrder,
                vec![3, 0, 7, 5, 1, 2, 6, 4],
                vec![4, 6, 2, 1, 5, 7, 0, 3],
            ),
        ];

        for (key, asc, desc) in expected {
            assert_eq!(
                orders.materialize_sorted(&all, key, SortDir::Asc, folder),
                asc,
                "ascending order for {key:?}"
            );
            assert_eq!(
                orders.materialize_sorted(&all, key, SortDir::Desc, folder),
                desc,
                "descending order for {key:?}"
            );
        }
    }

    #[test]
    fn random_order_is_seeded_and_stable() {
        let (columns, all) = sample();
        let orders = rebuilt(&columns, &all);
        let folder = None;

        let first = orders.materialize_sorted(&all, SortKey::Random(11), SortDir::Asc, folder);
        let again = orders.materialize_sorted(&all, SortKey::Random(11), SortDir::Asc, folder);
        let other = orders.materialize_sorted(&all, SortKey::Random(12), SortDir::Asc, folder);

        assert_eq!(first, again);
        assert_ne!(first, other);
        assert_eq!(first.len(), 8);
        let mut sorted = first.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..8).collect::<Vec<u32>>());

        assert_eq!(
            first,
            orders.materialize_sorted_fast(
                &all,
                &columns,
                SortKey::Random(11),
                SortDir::Asc,
                folder
            )
        );
        assert_eq!(
            first,
            orders.materialize_sorted(&all, SortKey::Random(11), SortDir::Desc, folder),
            "Random ignores SortDir"
        );
    }

    #[test]
    fn manual_folder_order_filters_and_dedupes() {
        let (columns, _) = sample();
        let mut orders = rebuilt(&columns, &bitmap(&[0, 3, 5]));

        orders.set_folder_manual_order(FolderId(4), vec![9, 3, 0, 9, 5, 3]);
        assert_eq!(
            orders.by_folder_manual.get(&FolderId(4)),
            Some(&vec![9, 3, 0, 5])
        );

        let matched = bitmap(&[0, 1, 3, 5, 9, 11]);
        assert_eq!(
            orders.materialize_sorted(
                &matched,
                SortKey::ManualFolderOrder,
                SortDir::Asc,
                Some(FolderId(4))
            ),
            vec![9, 3, 0, 5]
        );
        assert_eq!(
            orders.materialize_sorted(
                &matched,
                SortKey::ManualFolderOrder,
                SortDir::Desc,
                Some(FolderId(4))
            ),
            vec![5, 0, 3, 9]
        );

        let missing = orders.materialize_sorted(
            &matched,
            SortKey::ManualFolderOrder,
            SortDir::Asc,
            Some(FolderId(99)),
        );
        assert_eq!(missing, matched.iter().collect::<Vec<u32>>());

        let no_folder =
            orders.materialize_sorted(&matched, SortKey::ManualFolderOrder, SortDir::Asc, None);
        assert_eq!(no_folder, matched.iter().collect::<Vec<u32>>());
    }

    #[test]
    fn fast_path_matches_permutation_path_for_every_key_and_direction() {
        let (columns, all) = sample();
        let mut orders = rebuilt(&columns, &all);
        orders.set_folder_manual_order(FolderId(2), vec![7, 0, 5, 2, 6, 1, 4, 3]);

        let matches = [
            all.clone(),
            bitmap(&[1, 4, 6]),
            bitmap(&[0]),
            bitmap(&[]),
            bitmap(&[7, 3]),
        ];

        for key in keys() {
            for dir in [SortDir::Asc, SortDir::Desc] {
                for matched in &matches {
                    let classic = orders.materialize_sorted(matched, key, dir, Some(FolderId(2)));
                    let fast = orders.materialize_sorted_fast(
                        matched,
                        &columns,
                        key,
                        dir,
                        Some(FolderId(2)),
                    );
                    let adaptive = orders.materialize_sorted_with_columns(
                        matched,
                        &columns,
                        key,
                        dir,
                        Some(FolderId(2)),
                    );
                    assert_eq!(classic, fast, "{key:?} {dir:?} fast mismatch");
                    assert_eq!(classic, adaptive, "{key:?} {dir:?} adaptive mismatch");
                }
            }
        }
    }

    #[test]
    fn fast_path_sorts_only_the_matched_subset() {
        let mut columns = ColumnStore::default();
        let mut orders = PresortedOrders::default();
        let mut all = RoaringBitmap::new();
        for id in 0..1024u32 {
            columns.created_at_ms.push(i64::from(id));
            columns.name_lower.push(format!("item-{id:04}"));
            columns.size_bytes.push(u64::from(id % 7));
            columns.rating.push((id % 6) as u8);
            all.insert(id);
        }
        orders.rebuild_from_columns(&columns, &all);

        let matched = bitmap(&[900, 3, 512]);
        let classic = orders.materialize_sorted(&matched, SortKey::CreatedAt, SortDir::Desc, None);
        let fast = orders.materialize_sorted_fast(
            &matched,
            &columns,
            SortKey::CreatedAt,
            SortDir::Asc,
            None,
        );
        assert_eq!(classic, vec![900, 512, 3]);
        assert_eq!(fast, vec![3, 512, 900]);
        assert_eq!(
            orders.materialize_sorted_with_columns(
                &matched,
                &columns,
                SortKey::CreatedAt,
                SortDir::Desc,
                None
            ),
            classic
        );
    }
}
