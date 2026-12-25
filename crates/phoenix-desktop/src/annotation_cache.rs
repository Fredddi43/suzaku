//! Notes shown under tiles ("Show annotation"). `ItemSummary` carries no note text (it is the
//! shared row type of the desktop, the daemon and the phones), so tiles that want one ask this
//! cache: drawing a tile registers its id, the poll hook fetches the missing notes in one batched
//! read on a worker thread, and the next frame draws them. At most [`MAX_ENTRIES`] notes are kept.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use phoenix_core::ItemId;

/// Notes kept at once; the cache starts over when it grows past this.
const MAX_ENTRIES: usize = 4_000;
/// Ids asked for per batch.
const BATCH: usize = 256;

#[derive(Default)]
pub struct AnnotationCache {
    notes: Mutex<HashMap<u32, Option<String>>>,
    wanted: Mutex<Vec<u32>>,
    dirty: AtomicBool,
    fetching: AtomicBool,
    /// Bumped by every [`Self::clear`]. A fetch remembers the value it started under and its
    /// rows are dropped if a note was written (and the cache cleared) in the meantime, so a
    /// slow read of the old note can never refill the cache after the edit.
    generation: AtomicU64,
}

impl std::fmt::Debug for AnnotationCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AnnotationCache")
    }
}

impl AnnotationCache {
    /// The note of `id`: `Some(None)` is a known empty note, `None` is not fetched yet (and
    /// registers the id for the next batch).
    pub fn get_or_want(&self, id: ItemId) -> Option<Option<String>> {
        if let Some(note) = self
            .notes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id.0)
        {
            return Some(note.clone());
        }
        let mut wanted = self.wanted.lock().unwrap_or_else(|e| e.into_inner());
        if wanted.len() < BATCH && !wanted.contains(&id.0) {
            wanted.push(id.0);
        }
        None
    }

    /// The ids to fetch now (empty while a fetch is in flight).
    pub fn take_wanted(&self) -> Vec<u32> {
        if self.fetching.swap(true, Ordering::AcqRel) {
            return Vec::new();
        }
        let ids = std::mem::take(&mut *self.wanted.lock().unwrap_or_else(|e| e.into_inner()));
        if ids.is_empty() {
            self.fetching.store(false, Ordering::Release);
        }
        ids
    }

    /// The generation to hand to [`Self::fill_at`] for a fetch that starts now.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Stores a fetched batch (ids without a note are recorded as empty).
    pub fn fill(&self, ids: &[u32], rows: Vec<(u32, String)>) {
        self.fill_at(self.generation(), ids, rows);
    }

    /// Like [`Self::fill`] for a fetch that began under `generation`: when the cache was cleared
    /// since (a note changed), the rows may be stale and are dropped; the tiles ask again.
    pub fn fill_at(&self, generation: u64, ids: &[u32], rows: Vec<(u32, String)>) {
        let mut notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(Ordering::Acquire) != generation {
            drop(notes);
            self.dirty.store(true, Ordering::Release);
            self.fetching.store(false, Ordering::Release);
            return;
        }
        {
            if notes.len() + ids.len() > MAX_ENTRIES {
                notes.clear();
            }
            for id in ids {
                notes.insert(*id, None);
            }
            for (id, note) in rows {
                let note = note.trim().to_string();
                notes.insert(id, (!note.is_empty()).then_some(note));
            }
        }
        drop(notes);
        self.dirty.store(true, Ordering::Release);
        self.fetching.store(false, Ordering::Release);
    }

    /// Gives up the fetch started by [`Self::take_wanted`] (its worker could not be started):
    /// without this `fetching` stays set and no note is ever fetched again. The tiles register
    /// the ids afresh on their next draw.
    pub fn abort_fetch(&self) {
        self.fetching.store(false, Ordering::Release);
    }

    /// Forgets every note (an item edit or a library switch).
    pub fn clear(&self) {
        let mut notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        // Under the notes lock, so a concurrent `fill_at` sees either the old generation (and
        // its rows are wiped by this clear) or the new one (and is dropped).
        self.generation.fetch_add(1, Ordering::AcqRel);
        notes.clear();
        drop(notes);
        self.wanted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.dirty.store(true, Ordering::Release);
    }

    /// Whether new notes arrived since the last call (drives a repaint).
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetch_whose_worker_never_started_does_not_block_later_fetches() {
        let cache = AnnotationCache::default();
        assert_eq!(cache.get_or_want(ItemId(1)), None);
        assert_eq!(cache.take_wanted(), vec![1]);
        assert!(cache.take_wanted().is_empty(), "one fetch at a time");
        // The thread could not be spawned: the fetch is abandoned, not stuck forever.
        cache.abort_fetch();
        assert_eq!(
            cache.get_or_want(ItemId(1)),
            None,
            "the tile asks again on its next draw"
        );
        assert_eq!(cache.take_wanted(), vec![1]);
    }

    #[test]
    fn unknown_notes_are_requested_once_and_arrive_in_a_batch() {
        let cache = AnnotationCache::default();
        assert_eq!(cache.get_or_want(ItemId(1)), None);
        assert_eq!(cache.get_or_want(ItemId(1)), None, "asked once");
        assert_eq!(cache.get_or_want(ItemId(2)), None);
        let ids = cache.take_wanted();
        assert_eq!(ids, vec![1, 2]);
        assert!(cache.take_wanted().is_empty(), "one fetch at a time");
        cache.fill(&ids, vec![(1, "  a note ".to_string())]);
        assert_eq!(
            cache.get_or_want(ItemId(1)),
            Some(Some("a note".to_string()))
        );
        assert_eq!(
            cache.get_or_want(ItemId(2)),
            Some(None),
            "no note is a known state"
        );
        assert!(cache.take_dirty() && !cache.take_dirty());
        cache.clear();
        assert_eq!(cache.get_or_want(ItemId(1)), None);
    }

    #[test]
    fn a_fetch_that_started_before_a_note_changed_cannot_refill_the_cache() {
        let cache = AnnotationCache::default();
        assert_eq!(cache.get_or_want(ItemId(1)), None);
        let ids = cache.take_wanted();
        // The fetch starts (and reads the old note) ...
        let started = cache.generation();
        // ... the note is edited and the cache cleared while it is still running ...
        cache.clear();
        // ... then the slow fetch lands with the OLD text.
        cache.fill_at(started, &ids, vec![(1, "old note".to_string())]);
        assert_eq!(
            cache.get_or_want(ItemId(1)),
            None,
            "the stale rows were dropped, the tile asks again"
        );
        assert!(
            !cache.take_wanted().is_empty(),
            "and the next frame refetches it"
        );
        // A fetch that starts after the edit is stored.
        let fresh = cache.generation();
        cache.fill_at(fresh, &[1], vec![(1, "new note".to_string())]);
        assert_eq!(
            cache.get_or_want(ItemId(1)),
            Some(Some("new note".to_string()))
        );
    }
}
