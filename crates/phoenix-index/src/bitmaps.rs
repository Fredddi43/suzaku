//! Roaring-bitmap inverted indexes over tags, folders (direct + recursive), normalized
//! lowercase extensions, media kinds, OKLab colour bins, ratings, favourites, unseen, and trash.

use std::collections::{HashMap, HashSet};
use std::mem::size_of;

use phoenix_core::{
    ContentRating, Folder, FolderId, Item, ItemId, MediaKind, Tag, TagId, clamp_rating,
    normalize_ext,
};
use roaring::RoaringBitmap;

use crate::columns::IndexedItemRef;

#[derive(Debug, Default)]
pub struct BitmapStore {
    pub all_active: RoaringBitmap,
    pub trashed: RoaringBitmap,
    pub favourites: RoaringBitmap,
    pub unseen: RoaringBitmap,
    /// Union of all confirmed tag bitmaps (`by_tag.values()`), maintained incrementally so
    /// `TagPredicate::Untagged` subtracts one bitmap instead of iterating every tag.
    pub tagged: RoaringBitmap,
    pub by_folder_direct: HashMap<FolderId, RoaringBitmap>,
    pub by_folder_recursive: HashMap<FolderId, RoaringBitmap>,
    pub by_tag: HashMap<TagId, RoaringBitmap>,
    /// Union of each tag's direct confirmed items (`by_tag`) and the recursive sets of all
    /// descendant tags, mirroring `by_folder_recursive`.
    pub by_tag_recursive: HashMap<TagId, RoaringBitmap>,
    pub by_suggested_tag: HashMap<TagId, RoaringBitmap>,
    pub by_kind: HashMap<MediaKind, RoaringBitmap>,
    pub by_content_rating: HashMap<ContentRating, RoaringBitmap>,
    /// Keys are always normalized via `phoenix_core::normalize_ext`.
    pub by_ext: HashMap<String, RoaringBitmap>,
    pub by_oklab_bin: HashMap<u8, RoaringBitmap>,
    pub by_rating: [RoaringBitmap; 6],
    /// `id -> parent_id` snapshot from the last `rebuild_recursive_folders` call, used to restore
    /// recursive folder membership on incremental upserts without a full rebuild.
    folder_parent: HashMap<FolderId, FolderId>,
    /// `id -> parent_id` snapshot from the last `rebuild_recursive_tags` call, used to keep
    /// `by_tag_recursive` in sync during incremental tag edits.
    tag_parent: HashMap<TagId, TagId>,
    /// Direct child tags for each parent, mirroring `tag_parent` for fast bottom-up removal.
    tag_children: HashMap<TagId, Vec<TagId>>,
}

/// Picks the dominant palette swatch (largest area share), whose OKLab bin represents the item.
fn dominant_oklab_bin(item: &Item) -> Option<u8> {
    item.palettes
        .iter()
        .max_by(|a, b| a.ratio.total_cmp(&b.ratio))
        .map(|swatch| swatch.oklab_bin)
}

/// Output of [`compute_recursive_bitmaps`]: the folded recursive bitmaps plus the
/// normalized parent and child adjacency maps.
#[derive(Debug, Clone, PartialEq)]
pub struct RecursiveBitmaps<K>
where
    K: Eq + std::hash::Hash,
{
    pub recursive: HashMap<K, RoaringBitmap>,
    pub parent: HashMap<K, K>,
    pub children: HashMap<K, Vec<K>>,
}

/// Iteratively computes bottom-up recursive bitmap unions over a parent-pointer forest.
///
/// Runs leaf-peeling topological folding followed by a cycle-collapsing pass over any remaining
/// directed cycles, so arbitrarily deep chains never overflow the call stack while malformed
/// parent cycles still fold to the exact union of their connected component (`O(V + E)`).
pub fn compute_recursive_bitmaps<K>(
    links: &[(K, Option<K>)],
    direct: &HashMap<K, RoaringBitmap>,
    keep_empty: bool,
) -> RecursiveBitmaps<K>
where
    K: Copy + Eq + std::hash::Hash + Ord,
{
    let mut parent_map: HashMap<K, K> = HashMap::new();
    for &(id, parent_id) in links {
        match parent_id {
            Some(parent) => {
                parent_map.insert(id, parent);
            }
            None => {
                parent_map.remove(&id);
            }
        }
    }
    let mut children: HashMap<K, Vec<K>> = HashMap::new();
    for (&id, &parent) in &parent_map {
        children.entry(parent).or_default().push(id);
    }

    let mut ids: Vec<K> = direct.keys().copied().collect();
    for &(id, parent_id) in links {
        ids.push(id);
        if let Some(parent) = parent_id {
            ids.push(parent);
        }
    }
    ids.sort_unstable();
    ids.dedup();

    let n = ids.len();
    let index: HashMap<K, usize> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    let parent_idx: Vec<Option<usize>> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            parent_map
                .get(id)
                .and_then(|pid| index.get(pid).copied())
                .filter(|&pi| pi != i)
        })
        .collect();
    let mut pending = vec![0u32; n];
    for p in parent_idx.iter().flatten() {
        pending[*p] += 1;
    }
    let mut bitmaps: Vec<RoaringBitmap> = ids
        .iter()
        .map(|id| direct.get(id).cloned().unwrap_or_default())
        .collect();

    // Bottom-up iterative fold from leaves toward roots.
    let mut ready: Vec<usize> = (0..n).filter(|&i| pending[i] == 0).collect();
    while let Some(i) = ready.pop() {
        if let Some(p) = parent_idx[i] {
            if !bitmaps[i].is_empty() {
                let child_bm = bitmaps[i].clone();
                bitmaps[p] |= &child_bm;
            }
            pending[p] -= 1;
            if pending[p] == 0 {
                ready.push(p);
            }
        }
    }

    // Because every node has at most one parent, every node left with `pending > 0` lies on a
    // malformed directed cycle (with any tree branches already folded into its cycle nodes).
    let mut cycle_done = vec![false; n];
    for start in 0..n {
        if pending[start] == 0 || cycle_done[start] {
            continue;
        }
        let mut members = Vec::new();
        let mut cur = Some(start);
        let mut seen = HashSet::new();
        while let Some(node) = cur {
            if !seen.insert(node) {
                break;
            }
            members.push(node);
            cur = parent_idx[node];
        }
        let mut union = RoaringBitmap::new();
        for &m in &members {
            union |= &bitmaps[m];
        }
        for &m in &members {
            bitmaps[m] = union.clone();
            cycle_done[m] = true;
        }
    }

    let mut out = HashMap::with_capacity(n);
    for (i, bm) in bitmaps.into_iter().enumerate() {
        if keep_empty || !bm.is_empty() {
            out.insert(ids[i], bm);
        }
    }
    RecursiveBitmaps {
        recursive: out,
        parent: parent_map,
        children,
    }
}

impl BitmapStore {
    pub fn insert_rating(&mut self, item_id: ItemId, rating: u8) {
        let clamped = clamp_rating(rating) as usize;
        self.by_rating[clamped].insert(item_id.0);
    }

    pub fn insert_ext(&mut self, item_id: ItemId, ext: &str) {
        let trimmed = ext.trim().trim_start_matches('.');
        if !trimmed.bytes().any(|b| b.is_ascii_uppercase())
            && let Some(bitmap) = self.by_ext.get_mut(trimmed)
        {
            bitmap.insert(item_id.0);
            return;
        }
        let key = normalize_ext(ext);
        self.by_ext.entry(key).or_default().insert(item_id.0);
    }

    /// Removes `item_id` from every inverted bitmap (prevents stale IDs on delete/update).
    pub fn remove_item(&mut self, item_id: ItemId) {
        let id = item_id.0;
        self.all_active.remove(id);
        self.trashed.remove(id);
        self.favourites.remove(id);
        self.unseen.remove(id);
        self.tagged.remove(id);
        for bm in self.by_folder_direct.values_mut() {
            bm.remove(id);
        }
        for bm in self.by_folder_recursive.values_mut() {
            bm.remove(id);
        }
        for bm in self.by_tag.values_mut() {
            bm.remove(id);
        }
        for bm in self.by_tag_recursive.values_mut() {
            bm.remove(id);
        }
        for bm in self.by_suggested_tag.values_mut() {
            bm.remove(id);
        }
        for bm in self.by_kind.values_mut() {
            bm.remove(id);
        }
        for bm in self.by_content_rating.values_mut() {
            bm.remove(id);
        }
        for bm in self.by_ext.values_mut() {
            bm.remove(id);
        }
        for bm in self.by_oklab_bin.values_mut() {
            bm.remove(id);
        }
        for bm in &mut self.by_rating {
            bm.remove(id);
        }
    }

    /// Re-indexes one item. Update-safe: the item is fully removed from every bitmap first, so
    /// mutating folders, tags, ratings, or extensions never leaves stale IDs behind. Recursive
    /// folder membership is restored for the item's folders and their ancestor chain from the last
    /// `rebuild_recursive_folders` call.
    ///
    /// Precondition: no folder hierarchy changes (folder create, delete, or reparent) since that
    /// rebuild — hierarchy changes must be followed by `rebuild_recursive_folders`, which refreshes
    /// the `folder_parent` snapshot this restoration walks.
    pub fn upsert_item(&mut self, item: &Item) {
        self.remove_item(item.id);
        self.insert_item(item);
    }

    /// Indexes the item-table bitmaps (all fields except folder/tag/palette relations) for a
    /// distinct id during streaming bulk hydration.
    pub fn insert_item_fields(&mut self, item: &IndexedItemRef<'_>) {
        let id = item.id;
        if item.trashed {
            self.trashed.insert(id.0);
        } else {
            self.all_active.insert(id.0);
        }
        if item.favourite {
            self.favourites.insert(id.0);
        }
        if !item.seen {
            self.unseen.insert(id.0);
        }
        self.by_kind.entry(item.kind).or_default().insert(id.0);
        self.by_content_rating
            .entry(item.content_rating)
            .or_default()
            .insert(id.0);
        self.insert_ext(id, item.ext);
        self.insert_rating(id, item.rating);
    }

    /// Indexes an item that is not in any bitmap yet (a bulk build over distinct ids). Skipping
    /// the removal pass of [`BitmapStore::upsert_item`] matters at scale: it visits every
    /// bitmap (one per tag, folder and extension), so a 1.5M-item build spent minutes on it.
    pub fn insert_item(&mut self, item: &Item) {
        self.insert_item_fields(&IndexedItemRef::from(item));
        let id = item.id;
        for &folder in &item.folders {
            self.by_folder_direct
                .entry(folder)
                .or_default()
                .insert(id.0);
        }
        // Restore recursive membership (removed wholesale by `remove_item` above): the item
        // belongs to its own folders and every ancestor known from the last rebuild. The walk is
        // cycle-guarded so malformed parent pointers cannot loop.
        for &start in &item.folders {
            let mut current = Some(start);
            let mut seen = HashSet::new();
            while let Some(folder) = current {
                if !seen.insert(folder) {
                    break;
                }
                self.by_folder_recursive
                    .entry(folder)
                    .or_default()
                    .insert(id.0);
                current = self.folder_parent.get(&folder).copied();
            }
        }
        for assignment in &item.tags {
            if assignment.suggested {
                self.by_suggested_tag
                    .entry(assignment.tag_id)
                    .or_default()
                    .insert(id.0);
            } else {
                self.by_tag
                    .entry(assignment.tag_id)
                    .or_default()
                    .insert(id.0);
                self.insert_tag_recursive(id.0, assignment.tag_id);
                self.tagged.insert(id.0);
            }
        }
        if let Some(bin) = dominant_oklab_bin(item) {
            self.by_oklab_bin.entry(bin).or_default().insert(id.0);
        }
    }

    /// Rebuilds `by_folder_recursive` bottom-up: every folder's bitmap is the union of its direct
    /// items and the full recursive sets of all descendants. Parent-pointer cycles in malformed
    /// input are collapsed iteratively after leaf-peeling, so the fold is exact, cycle-safe,
    /// stack-safe, and O(V + E).
    ///
    /// This is the source of truth for the folder hierarchy: it also snapshots `folder_parent`,
    /// which `upsert_item` walks to restore recursive membership. Call it after any folder create,
    /// delete, or reparent, and before upserting items that must appear in subfolder queries.
    pub fn rebuild_recursive_folders(&mut self, folders: &[Folder]) {
        let links: Vec<(FolderId, Option<FolderId>)> =
            folders.iter().map(|f| (f.id, f.parent_id)).collect();
        self.rebuild_recursive_folder_links(&links);
    }

    /// Same as [`BitmapStore::rebuild_recursive_folders`], taking only `(folder_id, parent_id)`
    /// links so streaming hydration does not have to materialize full [`Folder`] rows.
    ///
    /// Runs iteratively (leaf-peeling topological fold + cycle-collapsing pass) so arbitrarily
    /// deep parent chains never overflow the call stack while malformed cycles still produce the
    /// exact union of their connected component.
    pub fn rebuild_recursive_folder_links(&mut self, folders: &[(FolderId, Option<FolderId>)]) {
        let computed = compute_recursive_bitmaps(folders, &self.by_folder_direct, true);
        self.by_folder_recursive = computed.recursive;
        self.folder_parent = computed.parent;
    }

    /// Rebuilds `by_tag_recursive` bottom-up: every tag's bitmap is the union of its direct
    /// confirmed items (`by_tag`) and the full recursive sets of all descendant tags. Parent
    /// cycles in malformed input are collapsed iteratively after leaf-peeling, so the fold is
    /// exact, cycle-safe, stack-safe, and O(V + E).
    pub fn rebuild_recursive_tags(&mut self, tags: &[Tag]) {
        let links: Vec<(TagId, Option<TagId>)> = tags.iter().map(|t| (t.id, t.parent_id)).collect();
        self.rebuild_recursive_tag_links(&links);
    }

    /// Same as [`BitmapStore::rebuild_recursive_tags`], taking only `(tag_id, parent_id)` links
    /// so streaming hydration does not have to materialize full [`Tag`] rows.
    ///
    /// Runs iteratively (leaf-peeling topological fold + cycle-collapsing pass) so arbitrarily
    /// deep parent chains never overflow the call stack while malformed cycles still produce the
    /// exact union of their connected component.
    pub fn rebuild_recursive_tag_links(&mut self, tags: &[(TagId, Option<TagId>)]) {
        let computed = compute_recursive_bitmaps(tags, &self.by_tag, false);
        self.by_tag_recursive = computed.recursive;
        self.tag_parent = computed.parent;
        self.tag_children = computed.children;
    }

    /// Read-only view of the current `child -> parent` tag hierarchy map.
    pub fn tag_parent_map(&self) -> &HashMap<TagId, TagId> {
        &self.tag_parent
    }

    /// Read-only view of the current `parent -> children` tag hierarchy map.
    pub fn tag_children_map(&self) -> &HashMap<TagId, Vec<TagId>> {
        &self.tag_children
    }

    /// Returns `true` if walking `tag_parent` from `start` enters a cycle or reaches `forbidden`.
    fn has_tag_cycle_from(&self, start: TagId, forbidden: Option<TagId>) -> bool {
        let mut current = Some(start);
        let mut seen = HashSet::new();
        while let Some(tag) = current {
            if forbidden == Some(tag) || !seen.insert(tag) {
                return true;
            }
            current = self.tag_parent.get(&tag).copied();
        }
        false
    }

    /// Rebuilds `by_tag_recursive` from the current `tag_parent` map (fallback when a corrupt
    /// parent cycle is encountered during an incremental tag hierarchy mutation).
    fn rebuild_recursive_tags_from_parents(&mut self) {
        let links: Vec<(TagId, Option<TagId>)> = self
            .tag_parent
            .iter()
            .map(|(&id, &parent)| (id, Some(parent)))
            .collect();
        self.rebuild_recursive_tag_links(&links);
    }

    /// Records a newly created tag's parent link without cloning bitmaps when the tag has no
    /// direct confirmed items. Falls back to [`Self::reparent_tag`] if `tag_id` already participates
    /// in the hierarchy, or to a full rebuild only if a cycle is detected.
    pub fn insert_tag_link(&mut self, tag_id: TagId, parent_id: Option<TagId>) {
        if self.tag_parent.contains_key(&tag_id) || self.tag_children.contains_key(&tag_id) {
            self.reparent_tag(tag_id, parent_id);
            return;
        }
        let Some(parent) = parent_id else {
            return;
        };
        if parent == tag_id || self.has_tag_cycle_from(parent, Some(tag_id)) {
            self.tag_parent.insert(tag_id, parent);
            self.rebuild_recursive_tags_from_parents();
            return;
        }
        self.tag_parent.insert(tag_id, parent);
        let kids = self.tag_children.entry(parent).or_default();
        if !kids.contains(&tag_id) {
            kids.push(tag_id);
        }
        if self.by_tag.get(&tag_id).is_some_and(|bm| !bm.is_empty()) {
            self.refresh_tag_ancestors_from(tag_id);
        }
    }

    /// Moves `tag_id` from its former parent to `new_parent` and refreshes only the affected old
    /// and new ancestor chains in `O(depth)` time. Falls back to a full rebuild only if an
    /// existing or newly introduced parent cycle is detected.
    pub fn reparent_tag(&mut self, tag_id: TagId, new_parent: Option<TagId>) {
        let old_parent = self.tag_parent.get(&tag_id).copied();
        if old_parent == new_parent {
            return;
        }
        let old_cyclic =
            old_parent.is_some_and(|p| p == tag_id || self.has_tag_cycle_from(p, None));
        let new_cyclic =
            new_parent.is_some_and(|p| p == tag_id || self.has_tag_cycle_from(p, Some(tag_id)));
        if old_cyclic || new_cyclic {
            match new_parent {
                Some(parent) => {
                    self.tag_parent.insert(tag_id, parent);
                }
                None => {
                    self.tag_parent.remove(&tag_id);
                }
            }
            self.rebuild_recursive_tags_from_parents();
            return;
        }
        if let Some(old) = self.tag_parent.remove(&tag_id)
            && let Some(children) = self.tag_children.get_mut(&old)
        {
            children.retain(|&c| c != tag_id);
            if children.is_empty() {
                self.tag_children.remove(&old);
            }
        }
        if let Some(parent) = new_parent {
            self.tag_parent.insert(tag_id, parent);
            let kids = self.tag_children.entry(parent).or_default();
            if !kids.contains(&tag_id) {
                kids.push(tag_id);
            }
        }
        if let Some(old) = old_parent {
            self.refresh_tag_ancestors_from(old);
        }
        if let Some(parent) = new_parent {
            self.refresh_tag_ancestors_from(parent);
        }
    }

    /// Inserts `item_id` into `by_tag_recursive` for `start` and every ancestor tag.
    fn insert_tag_recursive(&mut self, item_id: u32, start: TagId) {
        let mut current = Some(start);
        let mut seen = HashSet::new();
        while let Some(tag) = current {
            if !seen.insert(tag) {
                break;
            }
            self.by_tag_recursive
                .entry(tag)
                .or_default()
                .insert(item_id);
            current = self.tag_parent.get(&tag).copied();
        }
    }

    /// Removes `item_id` from `by_tag_recursive` starting at `start` and walking upward while
    /// neither the tag itself nor any direct child still contains `item_id`.
    fn remove_tag_recursive(&mut self, item_id: u32, start: TagId) {
        let mut current = Some(start);
        let mut seen = HashSet::new();
        while let Some(tag) = current {
            if !seen.insert(tag) {
                break;
            }
            let still_direct = self.by_tag.get(&tag).is_some_and(|bm| bm.contains(item_id));
            let still_child = self.tag_children.get(&tag).is_some_and(|kids| {
                kids.iter().any(|kid| {
                    self.by_tag_recursive
                        .get(kid)
                        .is_some_and(|bm| bm.contains(item_id))
                })
            });
            if still_direct || still_child {
                break;
            }
            if let Some(bm) = self.by_tag_recursive.get_mut(&tag) {
                bm.remove(item_id);
                if bm.is_empty() {
                    self.by_tag_recursive.remove(&tag);
                }
            }
            current = self.tag_parent.get(&tag).copied();
        }
    }

    /// Recomputes `by_tag_recursive` from `start` upward along `tag_parent` (used after a tag
    /// hierarchy mutation such as dropping a tag).
    fn refresh_tag_ancestors_from(&mut self, start: TagId) {
        let mut current = Some(start);
        let mut seen = HashSet::new();
        while let Some(tag) = current {
            if !seen.insert(tag) {
                break;
            }
            let mut members = self.by_tag.get(&tag).cloned().unwrap_or_default();
            if let Some(kids) = self.tag_children.get(&tag) {
                for kid in kids {
                    if let Some(sub) = self.by_tag_recursive.get(kid) {
                        members |= sub;
                    }
                }
            }
            if members.is_empty() {
                self.by_tag_recursive.remove(&tag);
            } else {
                self.by_tag_recursive.insert(tag, members);
            }
            current = self.tag_parent.get(&tag).copied();
        }
    }

    /// Recomputes `self.tagged` from `self.by_tag.values()`.
    pub fn rebuild_tagged(&mut self) {
        self.tagged.clear();
        for bm in self.by_tag.values() {
            self.tagged |= bm;
        }
    }

    fn refresh_tagged(&mut self, id: ItemId) {
        if !self.by_tag.values().any(|bm| bm.contains(id.0)) {
            self.tagged.remove(id.0);
        }
    }

    /// Clears `tagged` for every id in `candidates` that no longer has any confirmed tag: one
    /// subtraction per tag bitmap (stopping once nothing is left), however many ids there are.
    pub fn reconcile_tagged(&mut self, mut candidates: RoaringBitmap) {
        if candidates.is_empty() {
            return;
        }
        for bm in self.by_tag.values() {
            candidates -= bm;
            if candidates.is_empty() {
                return;
            }
        }
        self.tagged -= &candidates;
    }

    /// [`BitmapStore::add_tag`] that leaves `tagged` for the caller: an item that loses a
    /// confirmed tag is added to `maybe_untagged` for a later [`BitmapStore::reconcile_tagged`].
    pub fn add_tag_deferred(
        &mut self,
        id: ItemId,
        tag_id: TagId,
        suggested: bool,
        maybe_untagged: &mut RoaringBitmap,
    ) {
        if suggested {
            self.by_suggested_tag
                .entry(tag_id)
                .or_default()
                .insert(id.0);
            if let Some(confirmed) = self.by_tag.get_mut(&tag_id)
                && confirmed.remove(id.0)
            {
                self.remove_tag_recursive(id.0, tag_id);
                maybe_untagged.insert(id.0);
            }
        } else {
            self.by_tag.entry(tag_id).or_default().insert(id.0);
            self.insert_tag_recursive(id.0, tag_id);
            self.tagged.insert(id.0);
            if let Some(suggested_bm) = self.by_suggested_tag.get_mut(&tag_id) {
                suggested_bm.remove(id.0);
            }
        }
    }

    /// Inserts `id` under `tag_id` in the suggested or confirmed tag map, making sure the item
    /// never appears in both maps for the same tag.
    pub fn add_tag(&mut self, id: ItemId, tag_id: TagId, suggested: bool) {
        let mut maybe_untagged = RoaringBitmap::new();
        self.add_tag_deferred(id, tag_id, suggested, &mut maybe_untagged);
        self.reconcile_tagged(maybe_untagged);
    }

    /// [`BitmapStore::remove_tag`] that leaves `tagged` for the caller (see
    /// [`BitmapStore::add_tag_deferred`]).
    pub fn remove_tag_deferred(
        &mut self,
        id: ItemId,
        tag_id: TagId,
        maybe_untagged: &mut RoaringBitmap,
    ) {
        if let Some(confirmed) = self.by_tag.get_mut(&tag_id)
            && confirmed.remove(id.0)
        {
            self.remove_tag_recursive(id.0, tag_id);
            maybe_untagged.insert(id.0);
        }
        if let Some(suggested) = self.by_suggested_tag.get_mut(&tag_id) {
            suggested.remove(id.0);
        }
    }

    /// Removes `id` from both tag maps for `tag_id`.
    pub fn remove_tag(&mut self, id: ItemId, tag_id: TagId) {
        let mut maybe_untagged = RoaringBitmap::new();
        self.remove_tag_deferred(id, tag_id, &mut maybe_untagged);
        self.reconcile_tagged(maybe_untagged);
    }

    /// Replaces one item's tag assignments in bulk without scanning `by_tag` per removed tag.
    pub fn replace_item_tags(
        &mut self,
        id: ItemId,
        previous_tags: &[phoenix_core::TagAssignment],
        new_tags: &[phoenix_core::TagAssignment],
    ) {
        let mut removed_confirmed = Vec::new();
        for tag in previous_tags {
            if let Some(confirmed) = self.by_tag.get_mut(&tag.tag_id)
                && confirmed.remove(id.0)
            {
                removed_confirmed.push(tag.tag_id);
            }
            if let Some(suggested) = self.by_suggested_tag.get_mut(&tag.tag_id) {
                suggested.remove(id.0);
            }
        }
        let mut added_confirmed = Vec::new();
        for tag in new_tags {
            if tag.suggested {
                self.by_suggested_tag
                    .entry(tag.tag_id)
                    .or_default()
                    .insert(id.0);
                if let Some(confirmed) = self.by_tag.get_mut(&tag.tag_id)
                    && confirmed.remove(id.0)
                {
                    removed_confirmed.push(tag.tag_id);
                }
            } else {
                self.by_tag.entry(tag.tag_id).or_default().insert(id.0);
                if let Some(suggested) = self.by_suggested_tag.get_mut(&tag.tag_id) {
                    suggested.remove(id.0);
                }
                added_confirmed.push(tag.tag_id);
            }
        }
        for &tag_id in &added_confirmed {
            self.insert_tag_recursive(id.0, tag_id);
        }
        for &tag_id in &removed_confirmed {
            if !added_confirmed.contains(&tag_id) {
                self.remove_tag_recursive(id.0, tag_id);
            }
        }
        if !added_confirmed.is_empty() {
            self.tagged.insert(id.0);
        } else if !removed_confirmed.is_empty() {
            self.refresh_tagged(id);
        }
    }

    /// Replaces an item's folder memberships (direct and recursive) without touching any other
    /// inverted bitmap.
    pub fn replace_item_folders(
        &mut self,
        id: ItemId,
        previous_folders: &[FolderId],
        new_folders: &[FolderId],
    ) {
        if previous_folders == new_folders {
            return;
        }
        for &start in previous_folders {
            if let Some(bm) = self.by_folder_direct.get_mut(&start) {
                bm.remove(id.0);
            }
            let mut current = Some(start);
            let mut seen = HashSet::new();
            while let Some(folder) = current {
                if !seen.insert(folder) {
                    break;
                }
                if let Some(bm) = self.by_folder_recursive.get_mut(&folder) {
                    bm.remove(id.0);
                }
                current = self.folder_parent.get(&folder).copied();
            }
        }
        for &start in new_folders {
            self.by_folder_direct.entry(start).or_default().insert(id.0);
            let mut current = Some(start);
            let mut seen = HashSet::new();
            while let Some(folder) = current {
                if !seen.insert(folder) {
                    break;
                }
                self.by_folder_recursive
                    .entry(folder)
                    .or_default()
                    .insert(id.0);
                current = self.folder_parent.get(&folder).copied();
            }
        }
    }

    /// Removes a deleted tag from both tag maps and clears `tagged` for items that lost their
    /// last confirmed tag.
    pub fn drop_tag(&mut self, tag_id: TagId) {
        let mut maybe_untagged = RoaringBitmap::new();
        self.drop_tag_deferred(tag_id, &mut maybe_untagged);
        self.reconcile_tagged(maybe_untagged);
    }

    /// Collect confirmed members for one reconciliation after all deleted tags are gone.
    pub(crate) fn drop_tag_deferred(&mut self, tag_id: TagId, maybe_untagged: &mut RoaringBitmap) {
        self.by_suggested_tag.remove(&tag_id);
        self.by_tag_recursive.remove(&tag_id);
        if let Some(confirmed) = self.by_tag.remove(&tag_id) {
            *maybe_untagged |= confirmed;
        }
        // Promote direct children to `tag_id`'s former parent and refresh ancestors.
        let cyclic = self
            .tag_parent
            .get(&tag_id)
            .is_some_and(|&p| p == tag_id || self.has_tag_cycle_from(p, None));
        let former_parent = self.tag_parent.remove(&tag_id).filter(|&p| p != tag_id);
        let children: Vec<TagId> = self
            .tag_children
            .remove(&tag_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|&c| c != tag_id)
            .collect();
        if let Some(parent) = former_parent {
            let promoted: Vec<TagId> = children.iter().copied().filter(|&c| c != parent).collect();
            if let Some(siblings) = self.tag_children.get_mut(&parent) {
                siblings.retain(|&c| c != tag_id);
                for &child in &promoted {
                    if !siblings.contains(&child) {
                        siblings.push(child);
                    }
                }
                if siblings.is_empty() {
                    self.tag_children.remove(&parent);
                }
            } else if !promoted.is_empty() {
                self.tag_children.insert(parent, promoted);
            }
        }
        for child in children {
            match former_parent {
                Some(parent) if child != parent => {
                    self.tag_parent.insert(child, parent);
                }
                _ => {
                    self.tag_parent.remove(&child);
                }
            }
        }
        if cyclic {
            self.rebuild_recursive_tags_from_parents();
        } else if let Some(parent) = former_parent {
            self.refresh_tag_ancestors_from(parent);
        }
    }

    /// Promotes a suggested tag to a confirmed one.
    pub fn accept_suggested_tag(&mut self, id: ItemId, tag_id: TagId) {
        if let Some(suggested) = self.by_suggested_tag.get_mut(&tag_id) {
            suggested.remove(id.0);
        }
        self.by_tag.entry(tag_id).or_default().insert(id.0);
        self.insert_tag_recursive(id.0, tag_id);
        self.tagged.insert(id.0);
    }

    pub fn set_favourite(&mut self, id: ItemId, fav: bool) {
        if fav {
            self.favourites.insert(id.0);
        } else {
            self.favourites.remove(id.0);
        }
    }

    /// `seen == true` clears the unseen bitmap; `false` re-adds the item as unseen.
    pub fn set_seen(&mut self, id: ItemId, seen: bool) {
        if seen {
            self.unseen.remove(id.0);
        } else {
            self.unseen.insert(id.0);
        }
    }

    /// Replaces the item's rating, dropping it from its previous bucket first (clamped to `0..=5`).
    pub fn set_rating(&mut self, id: ItemId, rating: u8) {
        for bucket in &mut self.by_rating {
            bucket.remove(id.0);
        }
        self.insert_rating(id, rating);
    }

    pub fn set_trashed(&mut self, id: ItemId, trashed: bool) {
        if trashed {
            self.all_active.remove(id.0);
            self.trashed.insert(id.0);
        } else {
            self.trashed.remove(id.0);
            self.all_active.insert(id.0);
        }
    }

    /// Approximate heap footprint: serialized size of every bitmap plus map key overhead.
    pub fn estimated_heap_bytes(&self) -> usize {
        let mut total = 0usize;
        let mut add = |bitmap: &RoaringBitmap| total += bitmap.serialized_size();
        add(&self.all_active);
        add(&self.trashed);
        add(&self.favourites);
        add(&self.unseen);
        add(&self.tagged);
        for bitmap in self.by_folder_direct.values() {
            add(bitmap);
        }
        for bitmap in self.by_folder_recursive.values() {
            add(bitmap);
        }
        for bitmap in self.by_tag.values() {
            add(bitmap);
        }
        for bitmap in self.by_tag_recursive.values() {
            add(bitmap);
        }
        for bitmap in self.by_suggested_tag.values() {
            add(bitmap);
        }
        for bitmap in self.by_kind.values() {
            add(bitmap);
        }
        for bitmap in self.by_content_rating.values() {
            add(bitmap);
        }
        for bitmap in self.by_ext.values() {
            add(bitmap);
        }
        for bitmap in self.by_oklab_bin.values() {
            add(bitmap);
        }
        for bitmap in &self.by_rating {
            add(bitmap);
        }
        total += self.by_folder_direct.len() * size_of::<FolderId>();
        total += self.by_folder_recursive.len() * size_of::<FolderId>();
        total += self.by_tag.len() * size_of::<TagId>();
        total += self.by_tag_recursive.len() * size_of::<TagId>();
        total += self.by_suggested_tag.len() * size_of::<TagId>();
        total += self.by_kind.len() * size_of::<MediaKind>();
        total += self.by_content_rating.len() * size_of::<ContentRating>();
        total += self.by_ext.len() * size_of::<usize>();
        total += self.by_ext.keys().map(String::len).sum::<usize>();
        total += self.by_oklab_bin.len() * size_of::<u8>();
        total += self.folder_parent.len() * (size_of::<FolderId>() + size_of::<FolderId>());
        total += self.tag_parent.len() * (size_of::<TagId>() + size_of::<TagId>());
        total += self.tag_children.len() * (size_of::<TagId>() + size_of::<Vec<TagId>>());
        total += self
            .tag_children
            .values()
            .map(|kids| kids.capacity() * size_of::<TagId>())
            .sum::<usize>();
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{ColorSwatch, EagleId, Provenance, TagAssignment};

    fn item(id: u32) -> Item {
        Item {
            id: ItemId(id),
            eagle_id: EagleId(format!("i{id:013}")),
            name: format!("item {id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 0,
            width: 0,
            height: 0,
            duration_ms: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: false,
            trashed_at_ms: None,
            url: None,
            annotation: None,
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: vec![],
            tags: vec![],
            palettes: vec![],
            eagle_extra_json: None,
        }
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

    fn confirmed(tag_id: u32) -> TagAssignment {
        TagAssignment {
            tag_id: TagId(tag_id),
            suggested: false,
            provenance: Provenance {
                source: "test".into(),
                updated_at_ms: 0,
                confidence_bps: None,
            },
        }
    }

    fn suggested(tag_id: u32) -> TagAssignment {
        let mut assignment = confirmed(tag_id);
        assignment.suggested = true;
        assignment
    }

    #[test]
    fn upsert_update_and_remove_leave_no_stale_bits() {
        let mut store = BitmapStore::default();
        let mut it = item(1);
        it.folders = vec![FolderId(10)];
        it.tags = vec![confirmed(100)];
        it.rating = 3;
        it.palettes = vec![ColorSwatch {
            r: 0,
            g: 0,
            b: 0,
            ratio: 1.0,
            oklab_bin: 42,
        }];
        store.upsert_item(&it);
        assert!(store.all_active.contains(1));
        assert!(store.by_folder_direct[&FolderId(10)].contains(1));
        assert!(store.by_tag[&TagId(100)].contains(1));
        assert!(store.by_rating[3].contains(1));
        assert!(store.by_ext["png"].contains(1));
        assert!(store.by_oklab_bin[&42].contains(1));
        assert!(store.unseen.contains(1));

        // Update: move folder, promote tag to suggested, re-rate, re-ext, mark seen.
        it.folders = vec![FolderId(20)];
        it.tags = vec![suggested(100)];
        it.rating = 5;
        it.ext = "jpeg".into();
        it.seen = true;
        it.palettes = vec![ColorSwatch {
            r: 0,
            g: 0,
            b: 0,
            ratio: 1.0,
            oklab_bin: 7,
        }];
        store.upsert_item(&it);
        assert!(!store.by_folder_direct[&FolderId(10)].contains(1));
        assert!(store.by_folder_direct[&FolderId(20)].contains(1));
        assert!(!store.by_tag[&TagId(100)].contains(1));
        assert!(store.by_suggested_tag[&TagId(100)].contains(1));
        assert!(!store.by_rating[3].contains(1));
        assert!(store.by_rating[5].contains(1));
        assert!(!store.by_ext["png"].contains(1));
        assert!(store.by_ext["jpeg"].contains(1));
        assert!(!store.by_oklab_bin.contains_key(&42) || !store.by_oklab_bin[&42].contains(1));
        assert!(store.by_oklab_bin[&7].contains(1));
        assert!(!store.unseen.contains(1));
        assert!(store.favourites.is_empty() && store.trashed.is_empty());

        // Delete: every trace gone.
        store.remove_item(ItemId(1));
        assert!(store.all_active.is_empty());
        assert!(store.by_folder_direct[&FolderId(20)].is_empty());
        assert!(store.by_tag[&TagId(100)].is_empty());
        assert!(store.by_suggested_tag[&TagId(100)].is_empty());
        assert!(store.by_rating[5].is_empty());
        assert!(store.by_ext["jpeg"].is_empty());
        assert!(store.by_oklab_bin.values().all(|b| b.is_empty()));
    }

    #[test]
    fn ext_keys_are_case_insensitive_and_dot_normalized() {
        let mut store = BitmapStore::default();
        let mut png = item(1);
        png.ext = ".PNG".into();
        let mut webp = item(2);
        webp.ext = " WebP ".into();
        let mut no_ext = item(3);
        no_ext.ext = "gif".into();
        store.upsert_item(&png);
        store.upsert_item(&webp);
        store.upsert_item(&no_ext);
        assert!(store.by_ext["png"].contains(1));
        assert!(store.by_ext["webp"].contains(2));
        assert!(store.by_ext["gif"].contains(3));
        assert_eq!(store.by_ext.len(), 3);
        assert!(!store.by_ext.contains_key("PNG"));
        assert_eq!(store.by_ext[&"png".to_string()].len(), 1);
    }

    #[test]
    fn rating_greater_than_five_is_clamped_to_five() {
        let mut store = BitmapStore::default();
        let mut it = item(1);
        it.rating = 7;
        store.upsert_item(&it);
        assert!(store.by_rating[5].contains(1));
        for bucket in &store.by_rating[..5] {
            assert!(!bucket.contains(1));
        }
    }

    #[test]
    fn recursive_folder_union_spans_five_levels_and_resists_cycles() {
        let mut store = BitmapStore::default();
        for i in 1..=5u32 {
            let mut it = item(i);
            it.folders = vec![FolderId(i)];
            store.upsert_item(&it);
        }
        // One item filed directly in two folders (middle + leaf share an item).
        let mut shared = item(6);
        shared.folders = vec![FolderId(3), FolderId(5)];
        store.upsert_item(&shared);

        let folders = vec![
            folder(1, None),
            folder(2, Some(1)),
            folder(3, Some(2)),
            folder(4, Some(3)),
            folder(5, Some(4)),
        ];
        store.rebuild_recursive_folders(&folders);

        assert_eq!(
            store.by_folder_recursive[&FolderId(1)]
                .iter()
                .collect::<Vec<_>>(),
            (1..=6).collect::<Vec<_>>()
        );
        assert_eq!(
            store.by_folder_recursive[&FolderId(2)]
                .iter()
                .collect::<Vec<_>>(),
            vec![2, 3, 4, 5, 6]
        );
        assert_eq!(
            store.by_folder_recursive[&FolderId(3)]
                .iter()
                .collect::<Vec<_>>(),
            vec![3, 4, 5, 6]
        );
        assert_eq!(
            store.by_folder_recursive[&FolderId(4)]
                .iter()
                .collect::<Vec<_>>(),
            vec![4, 5, 6]
        );
        assert_eq!(
            store.by_folder_recursive[&FolderId(5)]
                .iter()
                .collect::<Vec<_>>(),
            vec![5, 6]
        );

        // Cycle-resistant: a malformed 2-cycle must terminate and still fold across the cycle.
        let mut a = item(7);
        a.folders = vec![FolderId(70)];
        let mut b = item(8);
        b.folders = vec![FolderId(80)];
        store.upsert_item(&a);
        store.upsert_item(&b);
        let cyclic = vec![folder(70, Some(80)), folder(80, Some(70))];
        store.rebuild_recursive_folders(&cyclic);
        let expected = vec![7, 8];
        for id in [FolderId(70), FolderId(80)] {
            let mut got = store.by_folder_recursive[&id].iter().collect::<Vec<_>>();
            got.sort_unstable();
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn tag_suggested_to_confirmed_transitions() {
        let mut store = BitmapStore::default();
        let id = ItemId(1);
        let tag = TagId(100);

        store.add_tag(id, tag, true);
        assert!(store.by_suggested_tag[&tag].contains(1));
        assert!(store.by_tag.get(&tag).is_none_or(|b| !b.contains(1)));

        store.accept_suggested_tag(id, tag);
        assert!(store.by_tag[&tag].contains(1));
        assert!(
            store
                .by_suggested_tag
                .get(&tag)
                .is_none_or(|b| !b.contains(1))
        );

        // Re-adding as confirmed is idempotent and never duplicates across maps.
        store.add_tag(id, tag, false);
        assert!(store.by_tag[&tag].contains(1));
        assert_eq!(store.by_tag[&tag].len(), 1);

        // Demote back to suggested.
        store.add_tag(id, tag, true);
        assert!(store.by_suggested_tag[&tag].contains(1));
        assert!(!store.by_tag[&tag].contains(1));

        store.remove_tag(id, tag);
        assert!(
            store
                .by_suggested_tag
                .get(&tag)
                .is_none_or(|b| !b.contains(1))
        );
        assert!(!store.by_tag[&tag].contains(1));
    }

    #[test]
    fn setters_for_favourite_seen_rating_and_trash_are_stale_free() {
        let mut store = BitmapStore::default();
        let it = item(1);
        let id = ItemId(1);
        store.upsert_item(&it);
        assert!(store.all_active.contains(1));
        assert!(store.unseen.contains(1));

        store.set_favourite(id, true);
        assert!(store.favourites.contains(1));
        store.set_favourite(id, false);
        assert!(store.favourites.is_empty());

        store.set_seen(id, true);
        assert!(store.unseen.is_empty());
        store.set_seen(id, false);
        assert!(store.unseen.contains(1));

        store.set_rating(id, 9);
        assert!(store.by_rating[5].contains(1));
        for bucket in &store.by_rating[..5] {
            assert!(!bucket.contains(1));
        }
        store.set_rating(id, 2);
        assert!(store.by_rating[2].contains(1));
        assert!(!store.by_rating[5].contains(1));

        store.set_trashed(id, true);
        assert!(store.all_active.is_empty());
        assert!(store.trashed.contains(1));
        store.set_trashed(id, false);
        assert!(store.all_active.contains(1));
        assert!(store.trashed.is_empty());
    }

    #[test]
    fn upsert_after_rebuild_keeps_recursive_folder_membership() {
        let mut store = BitmapStore::default();
        for i in 1..=5u32 {
            let mut it = item(i);
            it.folders = vec![FolderId(i)];
            store.upsert_item(&it);
        }
        let folders = vec![
            folder(1, None),
            folder(2, Some(1)),
            folder(3, Some(2)),
            folder(4, Some(3)),
            folder(5, Some(4)),
        ];
        store.rebuild_recursive_folders(&folders);
        assert!(store.by_folder_recursive[&FolderId(1)].contains(5));
        assert!(store.by_folder_recursive[&FolderId(5)].contains(5));

        // No-op re-upsert after a rebuild must not drop the item from recursive results
        // (regression: remove_item wiped recursive bits and upsert restored only direct ones).
        let mut refreshed = item(5);
        refreshed.folders = vec![FolderId(5)];
        store.upsert_item(&refreshed);
        assert!(store.by_folder_recursive[&FolderId(5)].contains(5));
        assert!(store.by_folder_recursive[&FolderId(1)].contains(5));

        // Moving the item to a sibling folder updates every affected recursive bitmap.
        let mut moved = item(5);
        moved.folders = vec![FolderId(4)];
        store.upsert_item(&moved);
        assert!(store.by_folder_recursive[&FolderId(4)].contains(5));
        assert!(store.by_folder_recursive[&FolderId(1)].contains(5));
        assert!(!store.by_folder_recursive[&FolderId(5)].contains(5));

        // Delete clears it everywhere, ancestors included.
        store.remove_item(ItemId(5));
        assert!(!store.by_folder_recursive[&FolderId(1)].contains(5));
        assert!(!store.by_folder_recursive[&FolderId(4)].contains(5));

        // The ancestor walk terminates on malformed parent cycles.
        let mut in_cycle = item(7);
        in_cycle.folders = vec![FolderId(70)];
        let cyclic = vec![folder(70, Some(80)), folder(80, Some(70))];
        store.rebuild_recursive_folders(&cyclic);
        store.upsert_item(&in_cycle);
        assert!(store.by_folder_recursive[&FolderId(70)].contains(7));
        assert!(store.by_folder_recursive[&FolderId(80)].contains(7));
    }

    #[test]
    fn estimated_heap_bytes_grows_with_indexed_items() {
        let mut store = BitmapStore::default();
        let empty = store.estimated_heap_bytes();
        for i in 1..=100u32 {
            let mut it = item(i);
            it.folders = vec![FolderId(10)];
            it.tags = vec![confirmed(100)];
            it.rating = (i % 6) as u8;
            it.ext = if i % 2 == 0 {
                "JPEG".into()
            } else {
                "jpg".into()
            };
            store.upsert_item(&it);
        }
        let populated = store.estimated_heap_bytes();
        assert!(empty <= populated);
        assert!(populated > 0);
    }

    #[test]
    fn tagged_bitmap_stays_exact_union_of_confirmed_tags_across_all_mutations() {
        let union_of_confirmed = |store: &BitmapStore| -> RoaringBitmap {
            let mut expected = RoaringBitmap::new();
            for bm in store.by_tag.values() {
                expected |= bm;
            }
            expected
        };

        let mut store = BitmapStore::default();
        let mut a = item(1);
        a.tags = vec![confirmed(10), confirmed(20)];
        let mut b = item(2);
        b.tags = vec![suggested(10)];
        let c = item(3);
        store.upsert_item(&a);
        store.upsert_item(&b);
        store.upsert_item(&c);
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(store.tagged.contains(1));
        assert!(!store.tagged.contains(2));
        assert!(!store.tagged.contains(3));

        // Removing one of two confirmed tags keeps item 1 tagged.
        store.remove_tag(ItemId(1), TagId(10));
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(store.tagged.contains(1));

        // Demoting the last confirmed tag to suggested clears item 1 from `tagged`.
        store.add_tag(ItemId(1), TagId(20), true);
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(!store.tagged.contains(1));

        // Promoting item 2's suggested tag marks item 2 tagged.
        store.accept_suggested_tag(ItemId(2), TagId(10));
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(store.tagged.contains(2));

        // Bulk replace_item_tags: item 3 gains confirmed(30), item 2 becomes suggested-only.
        store.replace_item_tags(ItemId(3), &[], &[confirmed(30), confirmed(40)]);
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(store.tagged.contains(3));
        store.replace_item_tags(ItemId(2), &[confirmed(10)], &[suggested(10)]);
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(!store.tagged.contains(2));

        // Dropping tag 30 keeps item 3 tagged (still has 40); dropping 40 clears item 3.
        store.add_tag(ItemId(1), TagId(30), false);
        assert!(store.tagged.contains(1));
        store.drop_tag(TagId(30));
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(!store.tagged.contains(1));
        assert!(store.tagged.contains(3));
        store.drop_tag(TagId(40));
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(store.tagged.is_empty());

        // Upsert + remove_item clear `tagged`.
        store.upsert_item(&a);
        assert!(store.tagged.contains(1));
        store.remove_item(ItemId(1));
        assert_eq!(store.tagged, union_of_confirmed(&store));
        assert!(store.tagged.is_empty());
    }

    #[test]
    fn rebuild_recursive_tag_links_handles_deep_chain_without_stack_overflow() {
        const DEPTH: u32 = 15_000;
        let mut store = BitmapStore::default();
        let mut leaf_item = item(42);
        leaf_item.tags = vec![confirmed(DEPTH)];
        store.upsert_item(&leaf_item);

        let links: Vec<(TagId, Option<TagId>)> = (1..=DEPTH)
            .map(|id| (TagId(id), (id > 1).then_some(TagId(id - 1))))
            .collect();
        store.rebuild_recursive_tag_links(&links);

        assert!(store.by_tag_recursive[&TagId(1)].contains(42));
        assert!(store.by_tag_recursive[&TagId(DEPTH / 2)].contains(42));
        assert!(store.by_tag_recursive[&TagId(DEPTH)].contains(42));
        assert_eq!(store.by_tag_recursive.len(), DEPTH as usize);
    }

    #[test]
    fn rebuild_recursive_folder_links_handles_deep_chain_and_parent_only_ids() {
        const DEPTH: u32 = 15_000;
        let mut store = BitmapStore::default();
        let mut leaf_item = item(99);
        leaf_item.folders = vec![FolderId(DEPTH)];
        store.upsert_item(&leaf_item);

        // Omit folder 1 as its own entry so it is referenced ONLY via `parent_id`.
        let links: Vec<(FolderId, Option<FolderId>)> = (2..=DEPTH)
            .map(|id| (FolderId(id), Some(FolderId(id - 1))))
            .collect();
        store.rebuild_recursive_folder_links(&links);

        assert!(store.by_folder_recursive[&FolderId(1)].contains(99));
        assert!(store.by_folder_recursive[&FolderId(DEPTH / 2)].contains(99));
        assert!(store.by_folder_recursive[&FolderId(DEPTH)].contains(99));
        assert_eq!(store.by_folder_recursive.len(), DEPTH as usize);
    }

    fn assert_recursive_tags_match_full_rebuild(
        store: &BitmapStore,
        links: &[(TagId, Option<TagId>)],
        context: &str,
    ) {
        let mut expected = BitmapStore {
            by_tag: store.by_tag.clone(),
            ..Default::default()
        };
        expected.rebuild_recursive_tag_links(links);
        assert_eq!(
            store.by_tag_recursive, expected.by_tag_recursive,
            "{context}: by_tag_recursive mismatch"
        );
        assert_eq!(
            store.tag_parent, expected.tag_parent,
            "{context}: tag_parent mismatch"
        );
        let normalize = |m: &HashMap<TagId, Vec<TagId>>| -> HashMap<TagId, Vec<TagId>> {
            m.iter()
                .filter(|(_, v)| !v.is_empty())
                .map(|(&k, v)| {
                    let mut sorted = v.clone();
                    sorted.sort_unstable();
                    (k, sorted)
                })
                .collect()
        };
        assert_eq!(
            normalize(&store.tag_children),
            normalize(&expected.tag_children),
            "{context}: tag_children mismatch"
        );
    }

    #[test]
    fn incremental_tag_create_reparent_and_delete_match_full_rebuild() {
        let mut store = BitmapStore::default();
        // Start with tags 1 -> 2 -> 3 -> 4 and a second tree 10 -> 11.
        let mut links: HashMap<TagId, Option<TagId>> = HashMap::from([
            (TagId(1), None),
            (TagId(2), Some(TagId(1))),
            (TagId(3), Some(TagId(2))),
            (TagId(4), Some(TagId(3))),
            (TagId(10), None),
            (TagId(11), Some(TagId(10))),
        ]);
        for (item_id, tag_id) in [(1, 1), (2, 2), (3, 3), (4, 4), (5, 10), (6, 11)] {
            let mut it = item(item_id);
            it.tags = vec![confirmed(tag_id)];
            store.upsert_item(&it);
        }
        let links_vec = |m: &HashMap<TagId, Option<TagId>>| -> Vec<(TagId, Option<TagId>)> {
            m.iter().map(|(&k, &v)| (k, v)).collect()
        };
        store.rebuild_recursive_tag_links(&links_vec(&links));
        assert_recursive_tags_match_full_rebuild(&store, &links_vec(&links), "initial");

        // 1. Insert brand-new empty child tag 5 under 4: zero bitmap changes, links updated.
        store.insert_tag_link(TagId(5), Some(TagId(4)));
        links.insert(TagId(5), Some(TagId(4)));
        assert_recursive_tags_match_full_rebuild(&store, &links_vec(&links), "insert empty child");
        // Adding an item to tag 5 now propagates up through 4 -> 3 -> 2 -> 1.
        store.add_tag(ItemId(7), TagId(5), false);
        assert_recursive_tags_match_full_rebuild(&store, &links_vec(&links), "add item to child");

        // 2. Reparent subtree 3 (with 4, 5) from 2 to 10 (cross-tree move).
        store.reparent_tag(TagId(3), Some(TagId(10)));
        links.insert(TagId(3), Some(TagId(10)));
        assert_recursive_tags_match_full_rebuild(&store, &links_vec(&links), "cross-tree reparent");

        // 3. Reparent 5 up to ancestor 10 (old parent 4 is below new parent 10).
        store.reparent_tag(TagId(5), Some(TagId(10)));
        links.insert(TagId(5), Some(TagId(10)));
        assert_recursive_tags_match_full_rebuild(&store, &links_vec(&links), "promote to ancestor");

        // 4. Reparent 5 down under sibling 11 (new parent 11 is below old parent 10).
        store.reparent_tag(TagId(5), Some(TagId(11)));
        links.insert(TagId(5), Some(TagId(11)));
        assert_recursive_tags_match_full_rebuild(
            &store,
            &links_vec(&links),
            "demote under sibling",
        );

        // 5. Reparent 3 to root (`None`).
        store.reparent_tag(TagId(3), None);
        links.insert(TagId(3), None);
        assert_recursive_tags_match_full_rebuild(&store, &links_vec(&links), "reparent to root");

        // 6. Chained deletion parent-first: delete 10 then 11 (5 promoted to root).
        store.drop_tag(TagId(10));
        links.remove(&TagId(10));
        links.insert(TagId(11), None);
        assert_recursive_tags_match_full_rebuild(&store, &links_vec(&links), "drop parent 10");

        store.drop_tag(TagId(11));
        links.remove(&TagId(11));
        links.insert(TagId(5), None);
        assert_recursive_tags_match_full_rebuild(&store, &links_vec(&links), "drop child 11");
    }

    #[test]
    fn incremental_tag_chained_delete_child_first_and_cycle_fallback_match_full_rebuild() {
        // Child-first chained deletion on 1 -> 2 -> 3 -> 4 (deleting 3 then 2).
        let mut store = BitmapStore::default();
        for i in 1..=4u32 {
            let mut it = item(i);
            it.tags = vec![confirmed(i)];
            store.upsert_item(&it);
        }
        store.rebuild_recursive_tag_links(&[
            (TagId(1), None),
            (TagId(2), Some(TagId(1))),
            (TagId(3), Some(TagId(2))),
            (TagId(4), Some(TagId(3))),
        ]);
        let mut maybe_untagged = RoaringBitmap::new();
        store.drop_tag_deferred(TagId(3), &mut maybe_untagged);
        store.drop_tag_deferred(TagId(2), &mut maybe_untagged);
        store.reconcile_tagged(maybe_untagged);
        assert_recursive_tags_match_full_rebuild(
            &store,
            &[(TagId(1), None), (TagId(4), Some(TagId(1)))],
            "child-first chained delete",
        );

        // Cycle fallback: introducing a cycle via `reparent_tag` collapses cleanly, and
        // breaking or deleting a node in the cycle restores exact acyclic bitmaps.
        let mut cyc = BitmapStore::default();
        for i in 1..=2u32 {
            let mut it = item(i);
            it.tags = vec![confirmed(i)];
            cyc.upsert_item(&it);
        }
        cyc.rebuild_recursive_tag_links(&[(TagId(1), None), (TagId(2), Some(TagId(1)))]);
        cyc.reparent_tag(TagId(1), Some(TagId(2)));
        assert_recursive_tags_match_full_rebuild(
            &cyc,
            &[(TagId(1), Some(TagId(2))), (TagId(2), Some(TagId(1)))],
            "cycle introduced by reparent",
        );
        // Deleting node 1 from a 2-cycle promotes node 2 to root with only item 2.
        cyc.drop_tag(TagId(1));
        assert_recursive_tags_match_full_rebuild(&cyc, &[(TagId(2), None)], "delete from 2-cycle");
    }
}
