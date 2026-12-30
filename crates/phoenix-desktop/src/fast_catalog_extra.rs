//! The in-RAM evaluation of [`crate::filters::ExtraQuery`] and of the search scope, as a second
//! `impl FastCatalog` so `fast_catalog.rs` only gains two call sites.
//!
//! Bitmap predicates (ratings, colour, folders, has-URL / has-note) are pure Roaring algebra.
//! Range predicates (date, size, resolution, duration, ratio) scan the columns of the slots that
//! are still candidates, in parallel, so a selective query scans little and the worst case over
//! 1.5 M items is a few milliseconds on the rayon pool. Both run on the query worker only
//! (`ExtraQuery::needs_worker` keeps them off the instant UI-thread path).

use rayon::prelude::*;
use roaring::RoaringBitmap;

use crate::fast_catalog::FastCatalog;
use crate::filters::{ExtraQuery, ItemColumns, SearchScope};

impl FastCatalog {
    /// The scalar columns of one slot, for the range predicates.
    fn item_columns(&self, slot: u32) -> ItemColumns {
        let s = slot as usize;
        let (w, h) = self
            .big_dims
            .get(&slot)
            .copied()
            .unwrap_or_else(|| (u32::from(self.dims[s].0), u32::from(self.dims[s].1)));
        let duration = self.duration_ms.get(s).copied().filter(|d| *d != u32::MAX);
        ItemColumns {
            created_ms: self.created_at_ms[s],
            modified_ms: self.modified_at_ms[s],
            size_bytes: self.size_bytes[s],
            width: w,
            height: h,
            duration_ms: duration.map(u64::from),
        }
    }

    /// Narrows `matched` by every predicate of `extra` except the search text.
    pub(crate) fn apply_extra(&self, matched: &mut RoaringBitmap, extra: &ExtraQuery) {
        // Exact ratings: bit `n` selects items rated `n` (0 = unrated).
        if extra.rating_set != 0 {
            let mut bm = RoaringBitmap::new();
            for (n, rated) in self.by_rating.iter().enumerate() {
                if extra.rating_set & (1 << n) != 0 {
                    bm |= rated;
                }
            }
            *matched &= &bm;
        }
        // Custom colour with tolerance: any palette swatch in a bin near the colour.
        if let Some(color) = &extra.custom_color {
            let mut bm = RoaringBitmap::new();
            for bin in color.bins() {
                if let Some(b) = self.by_oklab_bin.get(&bin) {
                    bm |= b;
                }
            }
            *matched &= &bm;
        }
        // Folder picks: the folder and everything below it.
        if !extra.folders.is_empty() {
            let mut bm = RoaringBitmap::new();
            for fid in &extra.folders {
                if let Some(b) = self.by_folder_recursive.get(fid) {
                    bm |= b;
                }
            }
            *matched &= &bm;
        }
        // Locked Eagle folders (and their descendants) stay hidden until unlocked.
        if !extra.excluded_folders.is_empty() {
            for fid in &extra.excluded_folders {
                if let Some(b) = self.by_folder_recursive.get(fid) {
                    *matched -= b;
                }
            }
        }
        // Tag Group filter: items with any confirmed tag belonging to the selected group.
        if let Some(tids) = &extra.tag_group_tags {
            if tids.is_empty() {
                matched.clear();
            } else {
                let mut bm = RoaringBitmap::new();
                for tid in tids {
                    if let Some(b) = self.by_tag.get(tid) {
                        bm |= b;
                    }
                }
                *matched &= &bm;
            }
        }
        match extra.has_url {
            Some(true) => *matched &= &self.has_url,
            Some(false) => *matched -= &self.has_url,
            None => {}
        }
        match extra.has_note {
            Some(true) => *matched &= &self.has_note,
            Some(false) => *matched -= &self.has_note,
            None => {}
        }
        // Keyword in the URL / note: the library resolved the hits against SQLite already.
        for (text, hits) in [
            (&extra.url_text, &extra.hits.url),
            (&extra.note_text, &extra.hits.note),
        ] {
            if text.is_empty() {
                continue;
            }
            let mut bm = RoaringBitmap::new();
            if let Some(ids) = hits {
                for &id in ids.iter() {
                    if let Some(slot) = self.slot_of(id) {
                        bm.insert(slot);
                    }
                }
            }
            *matched &= &bm;
        }
        if matched.is_empty() {
            return;
        }
        // Image-search results: only the ranked ids.
        if let Some(similar) = &extra.similar {
            let mut bm = RoaringBitmap::new();
            for &id in similar.ids.iter() {
                if let Some(slot) = self.slot_of(id) {
                    bm.insert(slot);
                }
            }
            *matched &= &bm;
        }
        // Semantic visual-meaning results: only the ranked ids (preserving cosine order).
        if let Some(semantic) = &extra.semantic {
            let mut bm = RoaringBitmap::new();
            for &id in semantic.ids.iter() {
                if let Some(slot) = self.slot_of(id) {
                    bm.insert(slot);
                }
            }
            *matched &= &bm;
        }
        // Range predicates last: they scan only what the cheap predicates left.
        let needs_scan = extra.added.is_some()
            || extra.modified.is_some()
            || !extra.size_bytes.is_unbounded()
            || !extra.width.is_unbounded()
            || !extra.height.is_unbounded()
            || !extra.duration_ms.is_unbounded()
            || extra.ratio.is_some();
        if needs_scan && !matched.is_empty() {
            let slots: Vec<u32> = matched.iter().collect();
            let keep: Vec<u32> = slots
                .into_par_iter()
                .filter(|&slot| extra.columns_match(&self.item_columns(slot)))
                .collect();
            *matched = RoaringBitmap::from_sorted_iter(keep).unwrap_or_default();
        }
    }

    /// Applies pre-resolved EXIF/GPS hits (inclusion or `-has:gps` exclusion) to `matched`.
    pub(crate) fn apply_exif_hits(
        &self,
        matched: &mut RoaringBitmap,
        hits: &Option<crate::filters::ExifHits>,
    ) {
        match hits {
            Some(crate::filters::ExifHits::Include(ids)) => {
                let mut bm = RoaringBitmap::new();
                for &id in ids.iter() {
                    if let Some(slot) = self.slot_of(id) {
                        bm.insert(slot);
                    }
                }
                *matched &= &bm;
            }
            Some(crate::filters::ExifHits::Exclude(ids)) => {
                let mut bm = RoaringBitmap::new();
                for &id in ids.iter() {
                    if let Some(slot) = self.slot_of(id) {
                        bm.insert(slot);
                    }
                }
                *matched -= &bm;
            }
            None => {
                matched.clear();
            }
        }
    }

    /// Narrows `matched` to items whose fields in `scope` contain `q`.
    ///
    /// `fts_item_ids` are the SQLite FTS hits for `q` over the scope's FTS columns (name, note,
    /// URL, tags, OCR). For queries shorter than three characters the supplied IDs only cover
    /// OCR. Match names in RAM as usual. URL and notes need three characters for the trigram
    /// index. Folder names, folder descriptions and extensions are always
    /// matched in RAM.
    pub(crate) fn apply_text(
        &self,
        matched: &mut RoaringBitmap,
        q: &str,
        scope: &SearchScope,
        fts_item_ids: Option<&[u32]>,
    ) {
        let needle = q.to_lowercase();
        let mut hits = RoaringBitmap::new();
        if let Some(fts_ids) = fts_item_ids {
            for &id in fts_ids {
                if let Some(slot) = self.slot_of(id) {
                    hits.insert(slot);
                }
            }
        }
        // Tag names match in RAM so tag searches are instant even when trigram tokenisation
        // missed a short token.
        if scope.tags {
            for (tid, tname) in &self.tag_names {
                if tname.contains(&needle)
                    && let Some(tbm) = self.by_tag.get(tid)
                {
                    hits |= tbm;
                }
            }
        }
        if scope.name && (fts_item_ids.is_none() || q.chars().take(3).count() < 3) {
            let candidates: Vec<u32> = matched.iter().filter(|s| !hits.contains(*s)).collect();
            let name_hits: Vec<u32> = candidates
                .into_par_iter()
                .filter(|&slot| self.name_lower[slot as usize].contains(&needle))
                .collect();
            for slot in name_hits {
                hits.insert(slot);
            }
        }
        if scope.folder_name {
            for (fid, fname) in &self.folder_names {
                if fname.contains(&needle)
                    && let Some(bm) = self.by_folder_direct.get(fid)
                {
                    hits |= bm;
                }
            }
        }
        if scope.folder_description {
            for (fid, desc) in &self.folder_descs {
                if desc.contains(&needle)
                    && let Some(bm) = self.by_folder_direct.get(fid)
                {
                    hits |= bm;
                }
            }
        }
        // `.jpg` reads as `jpg`; a bare "." names no extension (it must not match everything).
        let ext_needle = needle.trim_start_matches('.');
        if scope.extension && !ext_needle.is_empty() {
            for (ext, bm) in &self.by_ext {
                if ext.contains(ext_needle) {
                    hits |= bm;
                }
            }
        }
        *matched &= &hits;
    }

    /// The slots of an image-search result in rank order (best first), restricted to `matched`.
    pub(crate) fn similar_slots(
        &self,
        matched: &RoaringBitmap,
        ranked_ids: &[u32],
        limit: Option<usize>,
    ) -> Vec<u32> {
        let mut out = Vec::with_capacity(ranked_ids.len().min(limit.unwrap_or(usize::MAX)));
        for &id in ranked_ids {
            if let Some(slot) = self.slot_of(id)
                && matched.contains(slot)
            {
                out.push(slot);
                if limit.is_some_and(|l| out.len() >= l) {
                    break;
                }
            }
        }
        out
    }
}
