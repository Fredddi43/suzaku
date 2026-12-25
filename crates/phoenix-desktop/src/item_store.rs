//! The grid's item model: an id snapshot plus a chunked, LRU-bounded cache of hydrated rows.
//!
//! A query produces a [`QuerySnapshot`]: every matching id in display order plus the pixel
//! dimensions of each (a few MB even for 1.5 M results). The snapshot alone drives layout,
//! scroll math, selection ranges and Select All. The heavy [`ItemSummary`] rows are *hydrated*
//! lazily into 32-item chunks ([`ItemStore`]); at most [`MAX_CHUNKS`] chunks (about 16 k rows)
//! stay resident, the rest are evicted least-recently-used. A card whose chunk is not resident
//! draws a skeleton and asks a worker thread for the chunk (latest request wins, nearest the
//! viewport first); the worker wakes the UI when rows land.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use phoenix_core::ItemId;
use phoenix_protocol::ItemSummary;

/// Rows per hydrated chunk (32 rows = ~1 screenful, 8× faster visible-first paint on jumps).
pub const CHUNK_ITEMS: usize = 32;
/// Resident chunk cap (512 × 32 = 16,384 hydrated rows — same RAM cap, micro-chunk granularity).
pub const MAX_CHUNKS: usize = 512;
/// Concurrent hydration workers so scrolling never serializes behind one slow USB disk probe.
const HYDRATION_WORKERS: usize = 4;
/// Rows of the fast first-paint page that is shown before the full snapshot lands.
pub const FIRST_PAINT_ITEMS: usize = 512;
/// How often a failed chunk fetch is retried before the chunk stays a skeleton for this epoch.
const MAX_FETCH_ATTEMPTS: u8 = 3;
/// Pause before a failed fetch is retried (and the UI is woken to re-request it).
const RETRY_BACKOFF: Duration = Duration::from_millis(150);

static EPOCHS: AtomicU64 = AtomicU64::new(1);

/// A fresh, process-unique snapshot epoch.
pub fn next_epoch() -> u64 {
    EPOCHS.fetch_add(1, Ordering::Relaxed)
}

/// Every id a query matched, in display order, with each item's pixel dimensions.
///
/// Immutable once built; a new query (or a structural edit such as trashing an item) builds a
/// new snapshot with a new `epoch`, which is what caches keyed on the snapshot invalidate on.
#[derive(Debug)]
pub struct QuerySnapshot {
    pub epoch: u64,
    pub ids: Vec<u32>,
    /// `(width, height)` per id, scaled proportionally into `u16` (aspect ratio is all the
    /// layout needs). `(0, 0)` marks a file without pixel dimensions.
    pub dims: Vec<(u16, u16)>,
    /// `(id, position)` pairs sorted by id for O(log n) [`Self::index_of`], built off the UI
    /// thread by the query worker ([`Self::with_lookup`]) or lazily on first use.
    lookup: OnceLock<Vec<(u32, u32)>>,
}

impl QuerySnapshot {
    /// A snapshot of `ids` with matching `dims` (shorter `dims` are padded with `(0, 0)`).
    pub fn new(ids: Vec<u32>, mut dims: Vec<(u16, u16)>) -> Self {
        dims.resize(ids.len(), (0, 0));
        Self {
            epoch: next_epoch(),
            ids,
            dims,
            lookup: OnceLock::new(),
        }
    }

    /// The empty snapshot (a new epoch).
    pub fn empty() -> Self {
        Self::new(Vec::new(), Vec::new())
    }

    /// A snapshot covering exactly `items`, in order.
    pub fn from_items(items: &[ItemSummary]) -> Self {
        Self::new(
            items.iter().map(|it| it.id.0).collect(),
            items
                .iter()
                .map(|it| scale_dims(it.width, it.height))
                .collect(),
        )
    }

    /// Builds the id lookup now (call on a worker thread before delivering a huge snapshot).
    pub fn with_lookup(self) -> Self {
        self.lookup();
        self
    }

    /// True once the id lookup is built (so [`Self::index_of`] never sorts on the caller).
    pub fn has_lookup(&self) -> bool {
        self.lookup.get().is_some()
    }

    /// Builds the id lookup now if it is missing (call off the UI thread).
    pub fn ensure_lookup(&self) {
        self.lookup();
    }

    fn lookup(&self) -> &[(u32, u32)] {
        if let Some(pairs) = self.lookup.get() {
            return pairs;
        }
        // Sort OUTSIDE the cell: a rayon worker helping with this parallel sort may pick up
        // another job that needs the same lookup, and blocking it on an initialising cell would
        // deadlock the pool. Two racing builders just sort twice; the first one wins.
        let mut pairs: Vec<(u32, u32)> = self
            .ids
            .iter()
            .enumerate()
            .map(|(position, &id)| (id, position as u32))
            .collect();
        if pairs.len() >= 16_384 {
            use rayon::prelude::*;
            pairs.par_sort_unstable();
        } else {
            pairs.sort_unstable();
        }
        self.lookup.get_or_init(|| pairs)
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The id at display position `index`.
    pub fn id_at(&self, index: usize) -> Option<ItemId> {
        self.ids.get(index).map(|&id| ItemId(id))
    }

    /// Display position of `id` (the first one when a query somehow lists it twice).
    pub fn index_of(&self, id: ItemId) -> Option<usize> {
        let lookup = self.lookup();
        let at = lookup.partition_point(|&(other, _)| other < id.0);
        let &(found, position) = lookup.get(at)?;
        (found == id.0).then_some(position as usize)
    }

    /// Width / height of the item at `index`, clamped into `[min, max]`; `1.0` for items
    /// without dimensions.
    pub fn aspect(&self, index: usize, min: f32, max: f32) -> f32 {
        match self.dims.get(index) {
            Some(&(w, h)) if w > 0 && h > 0 => (f32::from(w) / f32::from(h)).clamp(min, max),
            _ => 1.0,
        }
    }

    /// A new snapshot (new epoch) without the items at the ascending positions `removed`.
    pub fn without_positions(&self, removed: &[usize]) -> Self {
        let keep = |index: usize| removed.binary_search(&index).is_err();
        let mut ids = Vec::with_capacity(self.ids.len().saturating_sub(removed.len()));
        let mut dims = Vec::with_capacity(ids.capacity());
        for (index, (&id, &dim)) in self.ids.iter().zip(&self.dims).enumerate() {
            if keep(index) {
                ids.push(id);
                dims.push(dim);
            }
        }
        let next = Self::new(ids, dims);
        if let Some(old) = self.lookup.get() {
            // Re-number the existing sorted lookup in O(n) instead of sorting 1.5 M pairs again.
            let pairs: Vec<(u32, u32)> = old
                .iter()
                .filter_map(|&(id, position)| {
                    let position = position as usize;
                    keep(position).then(|| {
                        let shift = removed.partition_point(|&r| r < position);
                        (id, (position - shift) as u32)
                    })
                })
                .collect();
            let _ = next.lookup.set(pairs);
        }
        next
    }
}

/// Snapshots below this size sort their id lookup inline in well under a millisecond, so a
/// background job would cost more than it saves.
const BG_LOOKUP_MIN_ITEMS: usize = 16_384;

/// Starts building `snapshot`'s id lookup on the rayon pool, so a snapshot installed on the UI
/// thread without one (the instant path) usually finds it ready by the time it needs it. A caller
/// that asks before the job finishes sorts its own copy (never blocks on the job). No-op when
/// the lookup already exists or the snapshot is small.
pub fn prewarm_lookup_bg(snapshot: &Arc<QuerySnapshot>) {
    if snapshot.len() < BG_LOOKUP_MIN_ITEMS || snapshot.has_lookup() {
        return;
    }
    let snapshot = Arc::clone(snapshot);
    rayon::spawn(move || snapshot.ensure_lookup());
}

/// Scales `(w, h)` proportionally so both fit `u16`.
pub fn scale_dims(width: u32, height: u32) -> (u16, u16) {
    let longest = width.max(height);
    if longest <= u32::from(u16::MAX) {
        return (width as u16, height as u16);
    }
    let factor = f64::from(u16::MAX) / f64::from(longest);
    let scale = |v: u32| ((f64::from(v) * factor).round() as u32).max(u32::from(v > 0)) as u16;
    (scale(width), scale(height))
}

/// A hydrated chunk as fetched from the library.
#[derive(Debug, Clone, Default)]
pub struct Hydrated {
    /// One slot per requested id, in request order; `None` when the row no longer exists.
    pub items: Vec<Option<ItemSummary>>,
    /// Thumbnails resolved on disk for these rows.
    pub media_paths: HashMap<ItemId, (PathBuf, u8)>,
}

/// Loads the rows for `ids`; `None` when the lookup failed or was interrupted (retried later).
pub type Fetcher = Arc<dyn Fn(&[u32]) -> Option<Hydrated> + Send + Sync>;

#[derive(Clone)]
struct Chunk {
    items: Vec<Option<ItemSummary>>,
    stamp: Cell<u64>,
}

struct Delivery {
    epoch: u64,
    chunk: usize,
    edit_seq: u64,
    data: Hydrated,
}

#[derive(Default)]
struct Wanted {
    snapshot: Option<Arc<QuerySnapshot>>,
    queue: Vec<usize>,
    in_flight: HashSet<(u64, usize)>,
    attempts: HashMap<(u64, usize), u8>,
}

/// State shared between the UI-thread store and its hydration worker.
struct Shared {
    wanted: Mutex<Wanted>,
    wake: Condvar,
    inbox: Mutex<Vec<Delivery>>,
    /// Bumped by every optimistic edit: a chunk read before an edit must not overwrite it.
    edit_seq: AtomicU64,
    /// Epoch of the snapshot the UI currently shows; the worker drops other epochs' work.
    epoch: AtomicU64,
    /// Bumped on large scroll jumps (> 6 chunks away) so stale off-screen hydration probes
    /// cancel immediately instead of blocking the new viewport.
    scroll_gen: Arc<AtomicU64>,
    closed: AtomicBool,
    started: AtomicBool,
    fetcher: Mutex<Option<Fetcher>>,
    waker: Mutex<Option<rune::Waker>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            wanted: Mutex::new(Wanted::default()),
            wake: Condvar::new(),
            inbox: Mutex::new(Vec::new()),
            edit_seq: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            scroll_gen: Arc::new(AtomicU64::new(0)),
            closed: AtomicBool::new(false),
            started: AtomicBool::new(false),
            fetcher: Mutex::new(None),
            waker: Mutex::new(None),
        }
    }

    fn lock_wanted(&self) -> std::sync::MutexGuard<'_, Wanted> {
        self.wanted.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake_ui(&self) {
        let waker = self.waker.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    /// The hydration worker: one chunk at a time, nearest first, until the store is dropped.
    fn run(self: &Arc<Self>) {
        loop {
            let (snapshot, chunk) = {
                let mut wanted = self.lock_wanted();
                loop {
                    if self.closed.load(Ordering::Acquire) {
                        return;
                    }
                    if let (Some(snapshot), Some(&chunk)) =
                        (wanted.snapshot.clone(), wanted.queue.first())
                    {
                        wanted.queue.remove(0);
                        wanted.in_flight.insert((snapshot.epoch, chunk));
                        break (snapshot, chunk);
                    }
                    wanted = self.wake.wait(wanted).unwrap_or_else(|e| e.into_inner());
                }
            };
            let key = (snapshot.epoch, chunk);
            let fetcher = self
                .fetcher
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let edit_seq = self.edit_seq.load(Ordering::Acquire);
            let fetch_scroll_gen = self.scroll_gen.load(Ordering::Acquire);
            let current = self.epoch.load(Ordering::Acquire) == snapshot.epoch;
            let ids = chunk_ids(&snapshot, chunk);
            let data = match (&fetcher, current, ids.is_empty()) {
                (Some(fetch), true, false) => fetch(ids),
                _ => {
                    self.lock_wanted().in_flight.remove(&key);
                    continue;
                }
            };
            match data {
                Some(data) => {
                    // A worker that finished after a jump can still supply rows, but its
                    // thumbnails must not outrank the new viewport in the decode queue.
                    let waker = self.waker.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if self.epoch.load(Ordering::Acquire) == snapshot.epoch
                        && self.scroll_gen.load(Ordering::Acquire) == fetch_scroll_gen
                        && let Some(waker) = waker
                    {
                        for (path, variant) in data.media_paths.values() {
                            if *variant == 0 {
                                crate::assets::prefetch_tile_eager(path, waker.clone());
                            }
                        }
                    }
                    self.inbox
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(Delivery {
                            epoch: snapshot.epoch,
                            chunk,
                            edit_seq,
                            data,
                        });
                    self.lock_wanted().in_flight.remove(&key);
                    self.wake_ui();
                }
                None => {
                    // If `scroll_gen` advanced while this chunk was fetching, it was cleanly
                    // cancelled by a large scroll jump: do NOT count it against `attempts` (so
                    // scrolling back later still hydrates it!) and do NOT re-enqueue or sleep.
                    if self.scroll_gen.load(Ordering::Acquire) != fetch_scroll_gen {
                        self.lock_wanted().in_flight.remove(&key);
                        continue;
                    }
                    // Interrupted by a newer query or a transient DB error: the worker re-queues
                    // the chunk itself a bounded number of times, without waking the UI (there is
                    // nothing new to paint until a retry succeeds and delivers rows).
                    let attempts = {
                        let mut wanted = self.lock_wanted();
                        wanted.in_flight.remove(&key);
                        let attempts = wanted.attempts.entry(key).or_insert(0);
                        *attempts += 1;
                        *attempts
                    };
                    if attempts < MAX_FETCH_ATTEMPTS {
                        // Only wait before re-queuing when nothing newer is waiting and the epoch
                        // is unchanged; never stall fresh viewport chunks behind an old retry sleep.
                        let should_sleep = {
                            let wanted = self.lock_wanted();
                            wanted.queue.is_empty()
                                && self.epoch.load(Ordering::Acquire) == key.0
                                && !self.closed.load(Ordering::Acquire)
                        };
                        if should_sleep {
                            std::thread::sleep(RETRY_BACKOFF);
                        }
                        let mut wanted = self.lock_wanted();
                        let current = wanted.snapshot.as_ref().is_some_and(|s| s.epoch == key.0)
                            && self.epoch.load(Ordering::Acquire) == key.0;
                        if current && !wanted.queue.contains(&chunk) {
                            wanted.queue.push(chunk);
                        }
                    }
                }
            }
        }
    }
}

fn chunk_ids(snapshot: &QuerySnapshot, chunk: usize) -> &[u32] {
    let start = (chunk * CHUNK_ITEMS).min(snapshot.ids.len());
    let end = (start + CHUNK_ITEMS).min(snapshot.ids.len());
    &snapshot.ids[start..end]
}

/// What an update changed, so the caller can keep its side caches (thumbnail paths) in step.
#[derive(Debug, Default)]
pub struct StoreUpdate {
    pub changed: bool,
    pub media: Vec<(ItemId, (PathBuf, u8))>,
    pub evicted: Vec<ItemId>,
}

/// The id snapshot plus its resident hydrated chunks.
pub struct ItemStore {
    snapshot: Arc<QuerySnapshot>,
    /// `false` while only the first-paint page of a still-running query is shown.
    complete: bool,
    chunks: HashMap<usize, Chunk>,
    /// Resident chunks kept across a same-query refresh whose ids did not move: they keep
    /// drawing (no placeholder flash) and are silently re-fetched, because their rows may
    /// have changed in the database.
    stale: HashSet<usize>,
    tick: Cell<u64>,
    cap: usize,
    shared: Arc<Shared>,
    /// Last `(id, position)` answered by [`Self::index_of`]: selection and filmstrip lookups
    /// repeat the same id every frame.
    hint: Cell<Option<(u32, usize)>>,
    /// Last viewport focus chunk; jumping more than 6 chunks away bumps `scroll_gen` and purges
    /// stale decode jobs so uncached regions paint immediately.
    last_focus_chunk: Cell<Option<usize>>,
}

impl Clone for ItemStore {
    fn clone(&self) -> Self {
        // A clone is a detached copy (headless tests compare states); it hydrates nothing.
        let mut copy = Self::from_snapshot(Arc::clone(&self.snapshot), self.complete);
        copy.chunks = self.chunks.clone();
        copy.stale = self.stale.clone();
        copy.cap = self.cap;
        copy
    }
}

impl std::fmt::Debug for ItemStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ItemStore")
            .field("len", &self.snapshot.len())
            .field("epoch", &self.snapshot.epoch)
            .field("complete", &self.complete)
            .field("resident_chunks", &self.chunks.len())
            .finish()
    }
}

impl Default for ItemStore {
    fn default() -> Self {
        Self::from_snapshot(Arc::new(QuerySnapshot::empty()), true)
    }
}

impl Drop for ItemStore {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.wake.notify_all();
    }
}

impl ItemStore {
    fn from_snapshot(snapshot: Arc<QuerySnapshot>, complete: bool) -> Self {
        let shared = Arc::new(Shared::new());
        shared.epoch.store(snapshot.epoch, Ordering::Release);
        Self {
            snapshot,
            complete,
            chunks: HashMap::new(),
            stale: HashSet::new(),
            tick: Cell::new(0),
            cap: MAX_CHUNKS,
            shared,
            hint: Cell::new(None),
            last_focus_chunk: Cell::new(None),
        }
    }

    /// A fully resident store over `items` (demo libraries, tests): nothing is ever evicted.
    pub fn from_items(items: Vec<ItemSummary>) -> Self {
        let snapshot = Arc::new(QuerySnapshot::from_items(&items));
        let mut store = Self::from_snapshot(snapshot, true);
        store.cap = usize::MAX;
        for (chunk, rows) in items.chunks(CHUNK_ITEMS).enumerate() {
            store.chunks.insert(
                chunk,
                Chunk {
                    items: rows.iter().cloned().map(Some).collect(),
                    stamp: Cell::new(0),
                },
            );
        }
        store
    }

    /// Overrides the resident chunk cap (tests).
    pub fn with_cap(mut self, cap: usize) -> Self {
        self.cap = cap.max(1);
        self
    }

    /// Wires the library fetcher and the UI waker used by the hydration worker.
    pub fn attach(&self, fetcher: Fetcher, waker: Option<rune::Waker>) {
        *self
            .shared
            .fetcher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(fetcher);
        *self.shared.waker.lock().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    /// Whether a hydration worker can run (a fetcher and a UI waker are attached).
    pub fn is_async(&self) -> bool {
        self.shared
            .fetcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
            && self
                .shared
                .waker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
    }

    // ── snapshot access ─────────────────────────────────────────────────────────────────

    pub fn snapshot(&self) -> &Arc<QuerySnapshot> {
        &self.snapshot
    }

    pub fn epoch(&self) -> u64 {
        self.snapshot.epoch
    }

    /// How many structural or row edits this store has seen (an in-flight chunk read from before
    /// an edit is discarded by comparing against it).
    pub fn edit_sequence(&self) -> u64 {
        self.shared.edit_seq.load(Ordering::Acquire)
    }

    /// Number of matching items (the snapshot length: there is no separate COUNT query).
    pub fn len(&self) -> usize {
        self.snapshot.len()
    }

    pub fn is_empty(&self) -> bool {
        self.snapshot.is_empty()
    }

    /// `false` while only the first-paint page of a still-running query is shown.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn id_at(&self, index: usize) -> Option<ItemId> {
        self.snapshot.id_at(index)
    }

    pub fn first_id(&self) -> Option<ItemId> {
        self.id_at(0)
    }

    pub fn last_id(&self) -> Option<ItemId> {
        self.len().checked_sub(1).and_then(|last| self.id_at(last))
    }

    /// Ids at positions `lo..=hi` (clamped), no hydration needed: Select All and Shift-range
    /// select run over the snapshot.
    pub fn ids_in(&self, lo: usize, hi: usize) -> impl Iterator<Item = ItemId> + '_ {
        let end = hi.saturating_add(1).min(self.len());
        let start = lo.min(end);
        self.snapshot.ids[start..end].iter().map(|&id| ItemId(id))
    }

    pub fn index_of(&self, id: ItemId) -> Option<usize> {
        if let Some((hit, position)) = self.hint.get()
            && hit == id.0
            && self.snapshot.ids.get(position) == Some(&id.0)
        {
            return Some(position);
        }
        let position = self.snapshot.index_of(id)?;
        self.hint.set(Some((id.0, position)));
        Some(position)
    }

    pub fn contains(&self, id: ItemId) -> bool {
        self.index_of(id).is_some()
    }

    // ── hydrated rows ───────────────────────────────────────────────────────────────────

    fn touch(&self, chunk: &Chunk) {
        let tick = self.tick.get() + 1;
        self.tick.set(tick);
        chunk.stamp.set(tick);
    }

    /// The hydrated row at `index`, or `None` for a cache miss (draw a skeleton).
    pub fn get(&self, index: usize) -> Option<&ItemSummary> {
        let chunk = self.chunks.get(&(index / CHUNK_ITEMS))?;
        self.touch(chunk);
        chunk.items.get(index % CHUNK_ITEMS)?.as_ref()
    }

    /// The hydrated row for `id`, if its chunk is resident.
    ///
    /// Never triggers a synchronous lookup sort when the snapshot's reverse index is still
    /// warming off-thread: if chunks are resident, scans only those resident chunks in memory.
    pub fn get_by_id(&self, id: ItemId) -> Option<&ItemSummary> {
        if self.chunks.is_empty() {
            return None;
        }
        if self.snapshot.has_lookup() {
            return self.get(self.index_of(id)?);
        }
        for chunk in self.chunks.values() {
            if let Some(item) = chunk.items.iter().flatten().find(|it| it.id == id) {
                self.touch(chunk);
                return Some(item);
            }
        }
        None
    }

    /// Mutable access to a resident row (optimistic edits). Bumps the edit sequence so an
    /// in-flight read of the same chunk cannot overwrite the edit.
    pub fn get_mut_by_id(&mut self, id: ItemId) -> Option<&mut ItemSummary> {
        let index = self.index_of(id)?;
        self.shared.edit_seq.fetch_add(1, Ordering::AcqRel);
        self.chunks
            .get_mut(&(index / CHUNK_ITEMS))?
            .items
            .get_mut(index % CHUNK_ITEMS)?
            .as_mut()
    }

    /// Resident rows in display order (assistant context, headless summaries). Never touches
    /// the database and never hydrates.
    pub fn resident(&self) -> impl Iterator<Item = &ItemSummary> + '_ {
        let mut keys: Vec<usize> = self.chunks.keys().copied().collect();
        keys.sort_unstable();
        keys.into_iter()
            .filter_map(|key| self.chunks.get(&key))
            .flat_map(|chunk| chunk.items.iter().flatten())
    }

    pub fn resident_chunks(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_chunk_resident(&self, chunk: usize) -> bool {
        self.chunks.contains_key(&chunk)
    }

    // ── installing data ─────────────────────────────────────────────────────────────────

    /// Replaces the whole snapshot. Resident chunks survive only for the leading `retain`
    /// positions that hold the same ids as before (the first-paint page that the full
    /// snapshot completes); everything else is dropped.
    pub fn install_snapshot(
        &mut self,
        snapshot: Arc<QuerySnapshot>,
        complete: bool,
        retain: usize,
    ) -> StoreUpdate {
        self.install_snapshot_inner(snapshot, complete, retain, false)
    }

    /// Preserve resident rows by id during a refresh. The first page is already
    /// current, other chunks are refreshed in the background without blanking the grid.
    pub fn install_refreshed_snapshot(
        &mut self,
        snapshot: Arc<QuerySnapshot>,
        complete: bool,
        retain: usize,
    ) -> StoreUpdate {
        self.install_snapshot_inner(snapshot, complete, retain, true)
    }

    fn install_snapshot_inner(
        &mut self,
        snapshot: Arc<QuerySnapshot>,
        complete: bool,
        retain: usize,
        keep_unchanged: bool,
    ) -> StoreUpdate {
        let keep_chunks = retain / CHUNK_ITEMS;
        let keep_len = keep_chunks * CHUNK_ITEMS;
        let same_prefix = keep_chunks > 0
            && snapshot.ids.len() >= keep_len
            && self.snapshot.ids.len() >= keep_len
            && snapshot.ids[..keep_len] == self.snapshot.ids[..keep_len];
        let mut update = StoreUpdate {
            changed: true,
            ..StoreUpdate::default()
        };
        let mut kept = HashMap::new();
        let mut stale = HashSet::new();
        let mut changed = Vec::new();
        for (key, chunk) in std::mem::take(&mut self.chunks) {
            let prefix = same_prefix && key < keep_chunks;
            let unchanged = keep_unchanged && {
                let old = chunk_ids(&self.snapshot, key);
                !old.is_empty() && old == chunk_ids(&snapshot, key)
            };
            if prefix || unchanged {
                if !prefix {
                    stale.insert(key);
                }
                kept.insert(key, chunk);
            } else if keep_unchanged {
                changed.push((key, chunk));
            } else {
                update
                    .evicted
                    .extend(chunk.items.iter().flatten().map(|i| i.id));
            }
        }
        if !changed.is_empty() {
            // The new snapshot can have 2M ids and a cold reverse lookup. Index only
            // changed resident slices, never sort the whole library during a refresh.
            let mut rows = HashMap::with_capacity(changed.len() * CHUNK_ITEMS);
            let mut keys = Vec::with_capacity(changed.len());
            for (key, chunk) in changed {
                keys.push(key);
                for row in chunk.items.into_iter().flatten() {
                    rows.insert(row.id, (row, chunk.stamp.get()));
                }
            }
            for key in keys {
                let ids = chunk_ids(&snapshot, key);
                let mut stamp = 0;
                let mut items = Vec::new();
                for (offset, &id) in ids.iter().enumerate() {
                    if let Some((row, touched)) = rows.remove(&ItemId(id)) {
                        if items.is_empty() {
                            items.resize_with(ids.len(), || None);
                        }
                        items[offset] = Some(row);
                        stamp = stamp.max(touched);
                    }
                }
                if !items.is_empty() {
                    stale.insert(key);
                    kept.insert(
                        key,
                        Chunk {
                            items,
                            stamp: Cell::new(stamp),
                        },
                    );
                }
            }
            update.evicted.extend(rows.into_keys());
        }
        self.chunks = kept;
        self.stale = stale;
        if self.snapshot.epoch != snapshot.epoch {
            self.shared.scroll_gen.fetch_add(1, Ordering::AcqRel);
            self.last_focus_chunk.set(None);
        }
        self.shared.epoch.store(snapshot.epoch, Ordering::Release);
        self.snapshot = snapshot;
        self.complete = complete;
        self.hint.set(None);
        update
    }

    /// Installs the first-paint page: a snapshot of just those rows with every chunk resident.
    pub fn install_first_page(
        &mut self,
        items: Vec<ItemSummary>,
        media: HashMap<ItemId, (PathBuf, u8)>,
        complete: bool,
    ) -> StoreUpdate {
        let snapshot = Arc::new(QuerySnapshot::from_items(&items).with_lookup());
        let mut update = self.install_snapshot(snapshot, complete, 0);
        for (key, rows) in items.chunks(CHUNK_ITEMS).enumerate() {
            for item in rows {
                if let Some(entry) = media.get(&item.id) {
                    update.media.push((item.id, entry.clone()));
                }
            }
            self.chunks.insert(
                key,
                Chunk {
                    items: rows.iter().cloned().map(Some).collect(),
                    stamp: Cell::new(0),
                },
            );
        }
        update
    }

    /// Inserts hydrated rows for `chunk` directly (synchronous paths and tests).
    pub fn insert_chunk(&mut self, chunk: usize, data: Hydrated) -> StoreUpdate {
        let mut update = StoreUpdate {
            changed: true,
            ..StoreUpdate::default()
        };
        for item in data.items.iter().flatten() {
            if let Some(entry) = data.media_paths.get(&item.id) {
                update.media.push((item.id, entry.clone()));
            }
        }
        let tick = self.tick.get() + 1;
        self.tick.set(tick);
        self.stale.remove(&chunk);
        self.chunks.insert(
            chunk,
            Chunk {
                items: data.items,
                stamp: Cell::new(tick),
            },
        );
        self.trim_chunks(&mut update);
        update
    }

    fn trim_chunks(&mut self, update: &mut StoreUpdate) {
        if self.chunks.len() <= self.cap {
            return;
        }
        let mut ages: Vec<_> = self
            .chunks
            .iter()
            .map(|(&key, c)| (c.stamp.get(), key))
            .collect();
        let excess = ages.len() - self.cap;
        ages.select_nth_unstable(excess - 1);
        for &(_, key) in &ages[..excess] {
            self.stale.remove(&key);
            if let Some(evicted) = self.chunks.remove(&key) {
                update
                    .evicted
                    .extend(evicted.items.into_iter().flatten().map(|i| i.id));
            }
        }
    }

    /// Applies finished worker deliveries (UI thread). Deliveries for another snapshot epoch,
    /// or read before a later optimistic edit, are dropped.
    pub fn drain_deliveries(&mut self) -> StoreUpdate {
        let deliveries =
            std::mem::take(&mut *self.shared.inbox.lock().unwrap_or_else(|e| e.into_inner()));
        let mut total = StoreUpdate::default();
        let edit_seq = self.shared.edit_seq.load(Ordering::Acquire);
        for delivery in deliveries {
            if delivery.epoch != self.snapshot.epoch {
                continue;
            }
            if delivery.edit_seq != edit_seq {
                // Read before an optimistic edit: dropped so it cannot overwrite the edit. The
                // chunk is still missing, so report a change: the repaint re-requests it.
                total.changed = true;
                continue;
            }
            let update = self.insert_chunk(delivery.chunk, delivery.data);
            total.changed |= update.changed;
            total.media.extend(update.media);
            total.evicted.extend(update.evicted);
        }
        total
    }

    // ── structural edits ────────────────────────────────────────────────────────────────

    /// Removes `ids` from the snapshot (trash, move out of the open folder): a new snapshot
    /// epoch, with resident cards shifted to their new slots. Only gaps need hydration.
    pub fn remove_ids(&mut self, ids: &HashSet<ItemId>) -> StoreUpdate {
        let mut positions: Vec<usize> = ids.iter().filter_map(|&id| self.index_of(id)).collect();
        if positions.is_empty() {
            return StoreUpdate::default();
        }
        positions.sort_unstable();
        positions.dedup();
        let first_chunk = positions[0] / CHUNK_ITEMS;
        self.shared.edit_seq.fetch_add(1, Ordering::AcqRel);
        let snapshot = Arc::new(self.snapshot.without_positions(&positions));
        let mut update = StoreUpdate {
            changed: true,
            ..StoreUpdate::default()
        };
        let was_stale = std::mem::take(&mut self.stale);
        for (key, chunk) in std::mem::take(&mut self.chunks) {
            if key < first_chunk {
                if was_stale.contains(&key) {
                    self.stale.insert(key);
                }
                self.chunks.insert(key, chunk);
                continue;
            }
            let stamp = chunk.stamp.get();
            for (offset, row) in chunk.items.into_iter().enumerate() {
                let Some(row) = row else { continue };
                let old = key * CHUNK_ITEMS + offset;
                let shift = positions.partition_point(|&p| p < old);
                if positions.get(shift) == Some(&old) {
                    update.evicted.push(row.id);
                    continue;
                }
                let index = old - shift;
                let new_key = index / CHUNK_ITEMS;
                let dest = self.chunks.entry(new_key).or_insert_with(|| Chunk {
                    items: vec![None; chunk_ids(&snapshot, new_key).len()],
                    stamp: Cell::new(stamp),
                });
                dest.stamp.set(dest.stamp.get().max(stamp));
                dest.items[index % CHUNK_ITEMS] = Some(row);
                if was_stale.contains(&key) {
                    self.stale.insert(new_key);
                }
            }
        }
        for (&key, chunk) in &self.chunks {
            if key >= first_chunk && chunk.items.iter().any(Option::is_none) {
                self.stale.insert(key);
            }
        }
        self.trim_chunks(&mut update);
        self.shared.scroll_gen.fetch_add(1, Ordering::AcqRel);
        self.last_focus_chunk.set(None);
        self.shared.epoch.store(snapshot.epoch, Ordering::Release);
        self.snapshot = snapshot;
        self.hint.set(None);
        update
    }

    // ── hydration requests ──────────────────────────────────────────────────────────────

    /// Chunks covering positions `first..end` that are not resident, nearest `focus` first.
    pub fn missing_chunks(&self, first: usize, end: usize, focus: usize) -> Vec<usize> {
        if self.snapshot.is_empty() || end <= first {
            return Vec::new();
        }
        let last = (end - 1).min(self.snapshot.len() - 1);
        let (lo, hi) = (first / CHUNK_ITEMS, last / CHUNK_ITEMS);
        let focus_chunk = focus / CHUNK_ITEMS;
        let mut missing: Vec<usize> = (lo..=hi)
            .filter(|c| !self.chunks.contains_key(c) || self.stale.contains(c))
            .collect();
        missing.sort_by_key(|&c| c.abs_diff(focus_chunk));
        missing
    }

    /// Returns the shared scroll-jump generation counter so a cancellable fetcher can abort
    /// disk path probes mid-chunk when the user jumps elsewhere in a huge list.
    pub fn scroll_generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared.scroll_gen)
    }

    /// Asks the worker for the missing chunks of `first..end` (latest request wins: chunks
    /// queued by an older request are dropped). Large jumps (> 6 chunks) also cancel stale
    /// queued thumbnail decodes and bump `scroll_gen` so the new viewport paints immediately.
    pub fn request_range(&self, first: usize, end: usize, focus: usize) {
        let focus_chunk = focus / CHUNK_ITEMS;
        if let Some(prev) = self.last_focus_chunk.get()
            && prev.abs_diff(focus_chunk) > 6
        {
            self.shared.scroll_gen.fetch_add(1, Ordering::AcqRel);
            crate::assets::bump_decode_generation();
        }
        self.last_focus_chunk.set(Some(focus_chunk));
        let missing = self.missing_chunks(first, end, focus);
        self.request_chunks(missing);
    }

    /// Asks for the chunks around `index` (viewer neighbours, keyboard navigation).
    pub fn request_around(&self, index: usize, radius: usize) {
        let first = index.saturating_sub(radius);
        self.request_range(first, index.saturating_add(radius).saturating_add(1), index);
    }

    fn request_chunks(&self, chunks: Vec<usize>) {
        if !self.is_async() {
            return;
        }
        let epoch = self.snapshot.epoch;
        {
            let mut wanted = self.shared.lock_wanted();
            let same = wanted.snapshot.as_ref().is_some_and(|s| s.epoch == epoch);
            if !same {
                wanted.snapshot = Some(Arc::clone(&self.snapshot));
                wanted.queue.clear();
                wanted.in_flight.clear();
                wanted.attempts.clear();
            }
            let queue: Vec<usize> = chunks
                .into_iter()
                .filter(|chunk| {
                    !wanted.in_flight.contains(&(epoch, *chunk))
                        && wanted.attempts.get(&(epoch, *chunk)).copied().unwrap_or(0)
                            < MAX_FETCH_ATTEMPTS
                })
                .collect();
            if wanted.queue == queue {
                return;
            }
            wanted.queue = queue;
        }
        self.shared.wake.notify_all();
        if !self.shared.started.swap(true, Ordering::AcqRel) {
            for idx in 0..HYDRATION_WORKERS {
                let shared = Arc::clone(&self.shared);
                let _ = std::thread::Builder::new()
                    .name(format!("suzaku-hydrate-{idx}"))
                    .spawn(move || shared.run());
            }
        }
    }

    /// Synchronously hydrates the missing chunks of `first..end` through the attached fetcher
    /// (headless runs and tests, where no worker thread exists).
    pub fn hydrate_blocking(&mut self, first: usize, end: usize) -> StoreUpdate {
        let fetcher = self
            .shared
            .fetcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut total = StoreUpdate::default();
        let Some(fetch) = fetcher else {
            return total;
        };
        for chunk in self.missing_chunks(first, end, first) {
            let ids = chunk_ids(&self.snapshot, chunk);
            if let Some(data) = fetch(ids) {
                let update = self.insert_chunk(chunk, data);
                total.changed |= update.changed;
                total.media.extend(update.media);
                total.evicted.extend(update.evicted);
            }
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{ContentRating, MediaKind};
    use std::sync::atomic::AtomicUsize;

    pub(crate) fn summary(id: u32) -> ItemSummary {
        ItemSummary {
            id: ItemId(id),
            name: format!("item {id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 10,
            width: 100,
            height: 50,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        }
    }

    fn snapshot_of(n: u32) -> Arc<QuerySnapshot> {
        Arc::new(QuerySnapshot::new(
            (1..=n).collect(),
            (1..=n).map(|_| (100, 50)).collect(),
        ))
    }

    fn counting_fetcher(calls: Arc<AtomicUsize>) -> Fetcher {
        Arc::new(move |ids: &[u32]| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(Hydrated {
                items: ids.iter().map(|&id| Some(summary(id))).collect(),
                media_paths: HashMap::new(),
            })
        })
    }

    fn store_with(n: u32) -> ItemStore {
        let mut store = ItemStore::default();
        store.install_snapshot(snapshot_of(n), true, 0);
        store
    }

    fn wait_until(store: &mut ItemStore, mut done: impl FnMut(&ItemStore) -> bool) {
        for _ in 0..400 {
            store.drain_deliveries();
            if done(store) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("hydration did not finish in time");
    }

    #[test]
    fn snapshot_answers_index_and_ids_without_hydrating() {
        let store = store_with(1_000);
        assert_eq!(store.len(), 1_000);
        assert_eq!(store.id_at(0), Some(ItemId(1)));
        assert_eq!(store.last_id(), Some(ItemId(1_000)));
        assert_eq!(store.index_of(ItemId(500)), Some(499));
        assert_eq!(store.index_of(ItemId(5_000)), None);
        assert!(store.get(10).is_none(), "nothing hydrated yet");
        let range: Vec<u32> = store.ids_in(2, 4).map(|id| id.0).collect();
        assert_eq!(range, vec![3, 4, 5], "range select reads ids only");
        let all: usize = store.ids_in(0, usize::MAX - 1).count();
        assert_eq!(all, 1_000, "select all never needs a chunk");
    }

    #[test]
    fn index_of_finds_ids_in_a_shuffled_snapshot() {
        let ids = vec![90, 7, 55, 3, 1_000_000];
        let snap = QuerySnapshot::new(ids.clone(), vec![]);
        for (position, id) in ids.iter().enumerate() {
            assert_eq!(snap.index_of(ItemId(*id)), Some(position));
        }
        assert_eq!(snap.index_of(ItemId(4)), None);
        assert_eq!(snap.dims.len(), ids.len(), "short dims are padded");
    }

    #[test]
    fn dims_scale_proportionally_into_u16() {
        assert_eq!(scale_dims(100, 50), (100, 50));
        let (w, h) = scale_dims(131_070, 65_535);
        assert_eq!((w, h), (65_535, 32_768));
        let (w, h) = scale_dims(70_000, 1);
        assert!(w == 65_535 && h == 1, "a nonzero side never rounds to zero");
        assert_eq!(scale_dims(0, 0), (0, 0));
    }

    #[test]
    fn aspect_clamps_and_defaults_for_missing_dims() {
        let snap = QuerySnapshot::new(vec![1, 2, 3], vec![(200, 100), (0, 0), (1000, 10)]);
        assert!((snap.aspect(0, 0.45, 2.4) - 2.0).abs() < 1e-6);
        assert_eq!(snap.aspect(1, 0.45, 2.4), 1.0);
        assert_eq!(snap.aspect(2, 0.45, 2.4), 2.4);
        assert_eq!(snap.aspect(9, 0.45, 2.4), 1.0);
    }

    #[test]
    fn worker_hydrates_requested_chunks_nearest_first_and_wakes_the_ui() {
        let mut store = store_with(5_000);
        let calls = Arc::new(AtomicUsize::new(0));
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        store.attach(
            counting_fetcher(Arc::clone(&calls)),
            Some(Arc::new(move || {
                w.fetch_add(1, Ordering::SeqCst);
            })),
        );
        assert!(store.is_async());
        // Rows 2,000..2,600 span chunks around focus 2,300 (`2_300 / CHUNK_ITEMS`).
        let lo = 2_000 / CHUNK_ITEMS;
        let hi = 2_599 / CHUNK_ITEMS;
        let focus_chunk = 2_300 / CHUNK_ITEMS;
        assert_eq!(store.missing_chunks(2_000, 2_600, 2_300)[0], focus_chunk);
        store.request_range(2_000, 2_600, 2_300);
        wait_until(&mut store, |s| (lo..=hi).all(|c| s.is_chunk_resident(c)));
        assert!(wakes.load(Ordering::SeqCst) >= 1, "the UI was woken");
        assert_eq!(store.get(2_300).map(|i| i.id), Some(ItemId(2_301)));
        assert_eq!(store.get_by_id(ItemId(2_301)).map(|i| i.id.0), Some(2_301));
        let expected_chunks = hi - lo + 1;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            expected_chunks,
            "one fetch per chunk"
        );
        // Re-requesting resident chunks does nothing.
        store.request_range(2_000, 2_600, 2_300);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(calls.load(Ordering::SeqCst), expected_chunks);
    }

    #[test]
    fn lru_evicts_the_least_recently_used_chunk() {
        let mut store = store_with(10_000).with_cap(3);
        let fetch = counting_fetcher(Arc::new(AtomicUsize::new(0)));
        store.attach(Arc::clone(&fetch), None);
        let hydrate = |store: &mut ItemStore, chunk: usize| {
            let ids = chunk_ids(&store.snapshot.clone(), chunk).to_vec();
            store.insert_chunk(chunk, fetch(&ids).unwrap())
        };
        hydrate(&mut store, 0);
        hydrate(&mut store, 1);
        hydrate(&mut store, 2);
        // Touch chunk 0 so chunk 1 is now the oldest.
        assert!(store.get(5).is_some());
        let update = hydrate(&mut store, 3);
        assert_eq!(store.resident_chunks(), 3, "cap holds");
        assert!(!store.is_chunk_resident(1), "chunk 1 was the LRU victim");
        assert!(store.is_chunk_resident(0) && store.is_chunk_resident(2));
        assert!(
            store.is_chunk_resident(3),
            "the new chunk is never its own victim"
        );
        assert_eq!(update.evicted.len(), CHUNK_ITEMS);
        let c1_lo = (CHUNK_ITEMS + 1) as u32;
        let c1_hi = (CHUNK_ITEMS * 2) as u32;
        assert!(
            update
                .evicted
                .iter()
                .all(|id| (c1_lo..=c1_hi).contains(&id.0))
        );
    }

    #[test]
    fn real_cap_keeps_about_sixteen_thousand_rows() {
        let mut store = store_with(40_000);
        let fetch = counting_fetcher(Arc::new(AtomicUsize::new(0)));
        for chunk in 0..(MAX_CHUNKS + 24) {
            let ids = chunk_ids(&store.snapshot.clone(), chunk).to_vec();
            store.insert_chunk(chunk, fetch(&ids).unwrap());
        }
        assert_eq!(store.resident_chunks(), MAX_CHUNKS);
        assert_eq!(store.resident().count(), MAX_CHUNKS * CHUNK_ITEMS);
    }

    #[test]
    fn stale_epoch_and_pre_edit_deliveries_are_dropped() {
        let mut store = store_with(600);
        let calls = Arc::new(AtomicUsize::new(0));
        store.attach(counting_fetcher(calls), Some(Arc::new(|| {})));
        store.request_range(0, CHUNK_ITEMS, 0);
        wait_until(&mut store, |s| s.is_chunk_resident(0));

        // An optimistic edit patches the resident row and bumps the edit sequence.
        store.get_mut_by_id(ItemId(3)).unwrap().rating = 5;
        assert_eq!(store.get_by_id(ItemId(3)).unwrap().rating, 5);

        // A delivery read before the edit must not clobber it.
        store.shared.inbox.lock().unwrap().push(Delivery {
            epoch: store.epoch(),
            chunk: 0,
            edit_seq: 0,
            data: Hydrated {
                items: (1..=CHUNK_ITEMS as u32)
                    .map(|id| Some(summary(id)))
                    .collect(),
                media_paths: HashMap::new(),
            },
        });
        assert!(
            store.drain_deliveries().changed,
            "the dropped read still reports a change so the missing chunk is re-requested"
        );
        assert_eq!(store.get_by_id(ItemId(3)).unwrap().rating, 5);

        // A delivery for an older snapshot epoch is dropped too.
        store.shared.inbox.lock().unwrap().push(Delivery {
            epoch: store.epoch() - 1,
            chunk: 1,
            edit_seq: store.shared.edit_seq.load(Ordering::SeqCst),
            data: Hydrated::default(),
        });
        assert!(!store.drain_deliveries().changed);
        assert!(!store.is_chunk_resident(1));
    }

    #[test]
    fn installing_a_full_snapshot_keeps_the_matching_first_paint_chunks() {
        let mut store = ItemStore::default();
        let first: Vec<ItemSummary> = (1..=512).map(summary).collect();
        store.install_first_page(first, HashMap::new(), false);
        assert!(!store.is_complete());
        let first_chunks = 512 / CHUNK_ITEMS;
        assert_eq!(store.resident_chunks(), first_chunks);
        let first_epoch = store.epoch();

        let full = Arc::new(QuerySnapshot::new(
            (1..=3_000).collect(),
            vec![(1, 1); 3_000],
        ));
        let update = store.install_snapshot(full, true, 512);
        assert!(store.is_complete());
        assert_ne!(store.epoch(), first_epoch, "a new snapshot is a new epoch");
        assert_eq!(store.len(), 3_000);
        assert_eq!(
            store.resident_chunks(),
            first_chunks,
            "first-paint chunks survive"
        );
        assert!(update.evicted.is_empty());
        assert!(store.get(100).is_some());

        // A snapshot whose prefix differs drops them.
        let other = Arc::new(QuerySnapshot::new(
            (1_000..4_000).collect(),
            vec![(1, 1); 3_000],
        ));
        store.install_snapshot(other, true, 512);
        assert_eq!(store.resident_chunks(), 0);
    }

    #[test]
    fn a_refresh_keeps_resident_chunks_whose_ids_did_not_move() {
        let mut store = ItemStore::from_items((1..=1_024).map(summary).collect());
        assert_eq!(store.resident_chunks(), 1_024 / CHUNK_ITEMS);
        let changed_chunk = 600 / CHUNK_ITEMS;
        let mut ids: Vec<u32> = (1..=1_024).collect();
        ids[600] = 9_999;
        let refreshed = Arc::new(QuerySnapshot::new(ids, vec![(1, 1); 1_024]));
        let update = store.install_refreshed_snapshot(refreshed, true, 0);
        assert!(store.is_chunk_resident(0) && store.is_chunk_resident(1));
        assert!(store.is_chunk_resident(changed_chunk));
        assert!(
            store.get(600).is_none(),
            "no old card for the replacement id"
        );
        assert_eq!(store.get(601).unwrap().id, ItemId(602));
        assert!(store.is_chunk_resident(changed_chunk + 1));
        assert!(store.get(10).is_some(), "no placeholder flash");
        assert_eq!(update.evicted, vec![ItemId(601)]);
        // The kept chunks are re-fetched silently because their rows may have changed.
        assert!(store.missing_chunks(0, 1_024, 0).contains(&0));
        store.insert_chunk(
            0,
            Hydrated {
                items: (1..=CHUNK_ITEMS as u32).map(|i| Some(summary(i))).collect(),
                media_paths: HashMap::new(),
            },
        );
        assert!(!store.missing_chunks(0, CHUNK_ITEMS, 0).contains(&0));
    }

    #[test]
    fn removing_ids_shifts_resident_cards_and_fetches_only_gaps() {
        let mut store = ItemStore::from_items((1..=600).map(summary).collect());
        let epoch = store.epoch();
        assert_eq!(store.resident_chunks(), 600usize.div_ceil(CHUNK_ITEMS));
        let mut gone = HashSet::new();
        gone.insert(ItemId(300));
        gone.insert(ItemId(5));
        let update = store.remove_ids(&gone);
        assert!(update.changed);
        assert_ne!(store.epoch(), epoch);
        assert_eq!(store.len(), 598);
        assert_eq!(store.index_of(ItemId(300)), None);
        assert_eq!(store.index_of(ItemId(6)), Some(4), "positions renumbered");
        assert_eq!(store.index_of(ItemId(301)), Some(298));
        assert_eq!(
            store.resident().count(),
            598,
            "a fully resident store keeps (and compacts) its rows"
        );
        assert_eq!(store.get(4).map(|i| i.id.0), Some(6));
        assert_eq!(store.get_by_id(ItemId(301)).map(|i| i.id.0), Some(301));

        // A database-backed store keeps loaded neighbours, including across a chunk boundary.
        let mut live = store_with(600);
        let fetch = counting_fetcher(Arc::new(AtomicUsize::new(0)));
        for chunk in 0..3 {
            let ids = chunk_ids(&live.snapshot.clone(), chunk).to_vec();
            live.insert_chunk(chunk, fetch(&ids).unwrap());
        }
        live.remove_ids(&HashSet::from([ItemId((CHUNK_ITEMS + 10) as u32)]));
        assert!(
            live.is_chunk_resident(0),
            "chunks before the removal survive"
        );
        assert_eq!(
            live.get(2 * CHUNK_ITEMS - 1).unwrap().id,
            ItemId((2 * CHUNK_ITEMS + 1) as u32)
        );
        assert!(live.get(3 * CHUNK_ITEMS - 1).is_none());
        assert_eq!(live.missing_chunks(0, 3 * CHUNK_ITEMS, 0), vec![2]);
    }

    #[test]
    fn refresh_reuses_moved_cards_even_before_the_lookup_is_ready() {
        let mut live = store_with(2_000);
        let fetch = counting_fetcher(Arc::new(AtomicUsize::new(0)));
        for key in 5..8 {
            let ids = chunk_ids(&live.snapshot, key);
            live.insert_chunk(key, fetch(ids).unwrap());
        }
        let next = Arc::new(QuerySnapshot::new((0..=2_000).collect(), vec![]));
        let update = live.install_refreshed_snapshot(next.clone(), true, 0);
        assert!(!next.has_lookup());
        assert_eq!(
            live.get(6 * CHUNK_ITEMS).unwrap().id,
            ItemId((6 * CHUNK_ITEMS) as u32)
        );
        assert!(live.get(5 * CHUNK_ITEMS).is_none());
        assert_eq!(update.evicted, vec![ItemId((8 * CHUNK_ITEMS) as u32)]);
        assert!(
            live.missing_chunks(5 * CHUNK_ITEMS, 8 * CHUNK_ITEMS, 0)
                .contains(&6)
        );
    }

    #[test]
    fn lazy_lookup_snapshot_resolves_and_removes_without_prebuilding() {
        // Shuffled ids so the lazy lookup really has to sort.
        let ids: Vec<u32> = (0..50_000u32).map(|i| (i * 7_919) % 50_000 + 1).collect();
        let snap = QuerySnapshot::new(ids.clone(), vec![]);
        assert!(!snap.has_lookup(), "new() never sorts eagerly");
        let next = snap.without_positions(&[0, 1]);
        assert!(
            !next.has_lookup(),
            "no lookup to renumber, so none is invented"
        );
        assert_eq!(next.len(), 49_998);
        assert_eq!(next.index_of(ItemId(ids[2])), Some(0));
        assert_eq!(next.index_of(ItemId(ids[0])), None);
        assert_eq!(snap.index_of(ItemId(ids[49_999])), Some(49_999));
        assert!(snap.has_lookup(), "index_of builds the lookup on first use");

        let big = Arc::new(QuerySnapshot::new(ids.clone(), vec![]));
        prewarm_lookup_bg(&big);
        // Whether or not the background job has finished, the answer is the same.
        assert_eq!(big.index_of(ItemId(ids[123])), Some(123));
        assert!(big.has_lookup());

        let small = Arc::new(QuerySnapshot::new(vec![3, 1, 2], vec![]));
        prewarm_lookup_bg(&small);
        assert_eq!(small.index_of(ItemId(2)), Some(2));
    }

    #[test]
    fn removal_renumbers_a_prebuilt_lookup() {
        let snap = QuerySnapshot::new((1..=1_000).collect(), vec![]).with_lookup();
        let next = snap.without_positions(&[0, 10, 999]);
        assert_eq!(next.len(), 997);
        assert_eq!(next.index_of(ItemId(2)), Some(0));
        assert_eq!(next.index_of(ItemId(12)), Some(9));
        assert_eq!(next.index_of(ItemId(1)), None);
        assert_eq!(next.index_of(ItemId(1_000)), None);
        assert_eq!(next.index_of(ItemId(998)), Some(995));
    }

    #[test]
    fn a_failed_fetch_retries_quietly_a_bounded_number_of_times() {
        let store = store_with(300);
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&attempts);
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        store.attach(
            Arc::new(move |_ids: &[u32]| {
                a.fetch_add(1, Ordering::SeqCst);
                None
            }),
            Some(Arc::new(move || {
                w.fetch_add(1, Ordering::SeqCst);
            })),
        );
        // One chunk request: the worker retries by itself, then gives up for this snapshot.
        store.request_range(0, CHUNK_ITEMS, 0);
        std::thread::sleep(RETRY_BACKOFF * 6);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            usize::from(MAX_FETCH_ATTEMPTS),
            "retries are bounded"
        );
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            0,
            "failures never wake the UI"
        );
        // Later requests for the same snapshot do not restart the retries.
        store.request_range(0, CHUNK_ITEMS, 0);
        std::thread::sleep(RETRY_BACKOFF * 2);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            usize::from(MAX_FETCH_ATTEMPTS)
        );
        assert!(!store.is_chunk_resident(0));
    }

    #[test]
    fn hydrate_blocking_fills_chunks_without_a_worker() {
        let mut store = store_with(1_000);
        store.attach(counting_fetcher(Arc::new(AtomicUsize::new(0))), None);
        assert!(!store.is_async(), "no waker, no worker");
        store.request_range(0, 10, 0);
        assert_eq!(store.resident_chunks(), 0, "async request is a no-op");
        let update = store.hydrate_blocking(0, 600);
        assert!(update.changed);
        assert_eq!(store.resident_chunks(), 600usize.div_ceil(CHUNK_ITEMS));
        assert_eq!(store.get(599).map(|i| i.id.0), Some(600));
    }

    #[test]
    fn from_items_store_is_fully_resident_and_never_evicts() {
        let store = ItemStore::from_items((1..=2_000).map(summary).collect());
        assert_eq!(store.len(), 2_000);
        assert_eq!(store.resident_chunks(), 2_000usize.div_ceil(CHUNK_ITEMS));
        assert_eq!(store.resident().count(), 2_000);
        assert_eq!(store.get(1_999).map(|i| i.id.0), Some(2_000));
        let cloned = store.clone();
        assert_eq!(cloned.resident().count(), 2_000);
    }

    #[test]
    fn requests_beyond_a_shrunken_snapshot_are_harmless() {
        let mut store = ItemStore::default();
        store.install_snapshot(
            Arc::new(QuerySnapshot::new((0..100).collect(), vec![(10, 10); 100])),
            true,
            0,
        );
        // A stand-in layout can still describe 1,000 items: nothing past 100 is requested.
        assert!(store.missing_chunks(900, 1_000, 950).is_empty());
        assert!(store.missing_chunks(100, 100, 100).is_empty());
        let expected: Vec<usize> = (0..100usize.div_ceil(CHUNK_ITEMS)).rev().collect();
        assert_eq!(store.missing_chunks(0, 1_000, 5_000), expected);
        store.request_range(900, 1_000, 950);
    }
}
