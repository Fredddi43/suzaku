//! Folder hover-scrub on subfolder cards and set cards.
//!
//! Hovering a folder card for ~25 ms loads up to [`FOLDER_SCRUB_MAX_FRAMES`] preview thumbnails
//! from the folder (and its non-locked descendants) off the UI thread, then maps the pointer's
//! horizontal position across the cover to one of those thumbnails. Moving across the card only
//! updates a shared [`rune::Pixels`] handle and [`rune::Live`] values, so scrubbing never rebuilds
//! the view. Locked folders are never scrubbed, and [`FolderScrubHub::clear_all`] purges all
//! cached frames whenever the app or any folder is locked or the library switches.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use phoenix_core::FolderId;
use rune::{Live, Pixels, Waker};

use crate::video_scrub::{ScrubFrameData, ScrubStrip, fraction, frame_index};

/// Maximum item thumbnails loaded per folder strip.
pub const FOLDER_SCRUB_MAX_FRAMES: usize = 16;
/// Longest edge of a decoded folder scrub preview in pixels.
pub const FOLDER_SCRUB_MAX_EDGE: u32 = 320;
/// Pointer dwell before starting folder preview loading.
pub const FOLDER_HOVER_DWELL: Duration = Duration::from_millis(25);
/// Quiet window after a wheel tick so scrolling never kicks off background decodes.
pub const FOLDER_SCROLL_QUIET: Duration = Duration::from_millis(20);
const _: () = assert!(FOLDER_SCROLL_QUIET.as_millis() < FOLDER_HOVER_DWELL.as_millis());
/// Maximum folders kept in the LRU cache.
pub const FOLDER_CACHE_MAX_FOLDERS: usize = 24;
/// Byte budget of the folder scrub LRU cache.
pub const FOLDER_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Decodes a batch of preview paths into a [`ScrubStrip`] off the UI thread.
pub type FolderLoader = Arc<dyn Fn(&[PathBuf], &AtomicBool) -> ScrubStrip + Send + Sync>;

type FolderStreamLoader =
    Arc<dyn Fn(&[PathBuf], &AtomicBool, &dyn Fn(ScrubStrip)) -> ScrubStrip + Send + Sync>;

fn default_folder_stream_loader() -> FolderStreamLoader {
    Arc::new(|paths, cancel, on_progress| decode_folder_strip(paths, cancel, on_progress))
}

fn decode_folder_strip(
    paths: &[PathBuf],
    cancel: &AtomicBool,
    on_progress: &dyn Fn(ScrubStrip),
) -> ScrubStrip {
    let target = paths.len().min(FOLDER_SCRUB_MAX_FRAMES);
    let mut frames = Vec::with_capacity(target);
    for path in paths {
        if cancel.load(Ordering::Acquire) {
            return ScrubStrip::default();
        }
        if frames.len() >= FOLDER_SCRUB_MAX_FRAMES {
            break;
        }
        if let Some((width, height, rgba)) =
            crate::assets::decode_preview_rgba(path, FOLDER_SCRUB_MAX_EDGE)
        {
            frames.push(ScrubFrameData {
                width,
                height,
                rgba: rgba.into(),
            });
            // Stream partial strips immediately on frame 1, frame 2, and every 2nd frame so folder
            // hover-scrub activates on the first decoded thumbnail instead of waiting for all 16.
            let n = frames.len();
            if n < target && (n == 1 || n % 2 == 0) {
                on_progress(ScrubStrip {
                    frames: frames.clone(),
                });
            }
        }
    }
    ScrubStrip { frames }
}

#[derive(Debug)]
struct FolderStripCache {
    entries: HashMap<FolderId, (ScrubStrip, u64)>,
    bytes: usize,
    tick: u64,
    max_folders: usize,
    max_bytes: usize,
}

impl Default for FolderStripCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            tick: 0,
            max_folders: FOLDER_CACHE_MAX_FOLDERS,
            max_bytes: FOLDER_CACHE_MAX_BYTES,
        }
    }
}

impl FolderStripCache {
    fn contains(&self, id: FolderId) -> bool {
        self.entries.contains_key(&id)
    }

    fn get(&mut self, id: FolderId) -> Option<&ScrubStrip> {
        self.tick += 1;
        let tick = self.tick;
        let (strip, stamp) = self.entries.get_mut(&id)?;
        *stamp = tick;
        Some(strip)
    }

    fn insert(&mut self, id: FolderId, strip: ScrubStrip) {
        self.tick += 1;
        if let Some((old, _)) = self.entries.remove(&id) {
            self.bytes -= old.bytes();
        }
        self.bytes += strip.bytes();
        self.entries.insert(id, (strip, self.tick));
        while self.entries.len() > self.max_folders
            || (self.bytes > self.max_bytes && self.entries.len() > 1)
        {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(key, _)| **key != id)
                .min_by_key(|(_, (_, stamp))| *stamp)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some((evicted, _)) = self.entries.remove(&oldest) {
                self.bytes -= evicted.bytes();
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

struct Job {
    id: FolderId,
    cancel: Arc<AtomicBool>,
}

struct Inner {
    cache: FolderStripCache,
    /// Transient in-flight partial strip for the currently hovered folder (never stored in the
    /// LRU `cache`, so cancelling or leaving before all frames finish never poisons `cache`).
    partial: Option<(FolderId, ScrubStrip)>,
    hovered: Option<FolderId>,
    hover_fraction: f32,
    pending_pointer: Option<(FolderId, f32)>,
    shown: Option<(FolderId, usize)>,
    job: Option<Job>,
    last_wheel: Option<Instant>,
    /// Generation bumped on `clear_all()` so in-flight jobs started before a lock/library switch
    /// never write stale frames into the cache.
    epoch: u64,
}

enum PathsSource {
    Ready(Vec<PathBuf>),
    Resolve(Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>),
}

struct QueuedTask {
    id: FolderId,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    source: PathsSource,
}

const MAX_WORKERS: usize = 2;

struct FolderWorker {
    state: Mutex<WorkerState>,
    wake: Condvar,
}

#[derive(Default)]
struct WorkerState {
    pending: Option<QueuedTask>,
    workers: usize,
    busy: usize,
}

impl FolderWorker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WorkerState::default()),
            wake: Condvar::new(),
        })
    }

    fn submit(self: &Arc<Self>, hub: &FolderScrubHub, task: QueuedTask) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending = Some(task);
        let should_spawn = st.busy >= st.workers && st.workers < MAX_WORKERS;
        if should_spawn {
            st.workers += 1;
        }
        self.wake.notify_one();
        drop(st);
        if should_spawn {
            let worker = Arc::clone(self);
            let worker_hub = hub.clone();
            let spawned = std::thread::Builder::new()
                .name("suzaku-folder-scrub".into())
                .spawn(move || {
                    let hub = worker_hub;
                    struct WorkerGuard {
                        worker: Arc<FolderWorker>,
                        armed: bool,
                    }
                    impl Drop for WorkerGuard {
                        fn drop(&mut self) {
                            if self.armed {
                                let mut st =
                                    self.worker.state.lock().unwrap_or_else(|e| e.into_inner());
                                st.workers = st.workers.saturating_sub(1);
                            }
                        }
                    }
                    struct BusyGuard(Arc<FolderWorker>);
                    impl Drop for BusyGuard {
                        fn drop(&mut self) {
                            let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.busy = st.busy.saturating_sub(1);
                        }
                    }
                    let mut guard = WorkerGuard {
                        worker: Arc::clone(&worker),
                        armed: true,
                    };
                    loop {
                        let task = {
                            let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(t) = st.pending.take() {
                                st.busy += 1;
                                t
                            } else {
                                let (mut st, _) = worker
                                    .wake
                                    .wait_timeout(st, Duration::from_secs(5))
                                    .unwrap_or_else(|e| e.into_inner());
                                match st.pending.take() {
                                    Some(t) => {
                                        st.busy += 1;
                                        t
                                    }
                                    None => {
                                        st.workers = st.workers.saturating_sub(1);
                                        guard.armed = false;
                                        return;
                                    }
                                }
                            }
                        };
                        let _busy = BusyGuard(Arc::clone(&worker));
                        let task_id = task.id;
                        let task_epoch = task.epoch;
                        let task_cancel = Arc::clone(&task.cancel);
                        let panicked =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                if task.cancel.load(Ordering::Acquire) {
                                    hub.finish_job(task.id, task.epoch, &task.cancel, None);
                                    return;
                                }
                                let paths = match task.source {
                                    PathsSource::Ready(p) => p,
                                    PathsSource::Resolve(f) => f(),
                                };
                                if task.cancel.load(Ordering::Acquire) || paths.is_empty() {
                                    hub.finish_job(task.id, task.epoch, &task.cancel, None);
                                    return;
                                }
                                let strip = (hub.loader)(&paths, &task.cancel, &|partial| {
                                    hub.update_partial_strip(
                                        task.id,
                                        task.epoch,
                                        &task.cancel,
                                        partial,
                                    );
                                });
                                if task.cancel.load(Ordering::Acquire) || strip.is_empty() {
                                    hub.finish_job(task.id, task.epoch, &task.cancel, None);
                                } else {
                                    hub.finish_job(task.id, task.epoch, &task.cancel, Some(strip));
                                }
                            }))
                            .is_err();
                        if panicked {
                            hub.finish_job(task_id, task_epoch, &task_cancel, None);
                        }
                    }
                });
            if spawned.is_err() {
                let failed = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.workers = st.workers.saturating_sub(1);
                    (st.workers == 0).then(|| st.pending.take()).flatten()
                };
                if let Some(task) = failed {
                    hub.finish_job(task.id, task.epoch, &task.cancel, None);
                }
            }
        }
    }
}

/// Shared hover-scrub state for subfolder and set cards.
#[derive(Clone)]
pub struct FolderScrubHub {
    inner: Arc<Mutex<Inner>>,
    loader: FolderStreamLoader,
    worker: Arc<FolderWorker>,
    waker: Arc<Mutex<Option<Waker>>>,
    dirty: Arc<AtomicU64>,
    /// The scrubbed preview image drawn over the hovered folder cover.
    pub display: Pixels,
    /// Pointer fraction across the hovered folder cover (drives the 2 px bottom progress bar).
    pub progress: Live<f32>,
    /// Opacity of the folder scrub overlay (`0.0` while idle/loading, `1.0` while scrubbing).
    pub visible: Live<f32>,
}

impl std::fmt::Debug for FolderScrubHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FolderScrubHub")
            .field("hovered", &self.hovered())
            .finish_non_exhaustive()
    }
}

impl Default for FolderScrubHub {
    fn default() -> Self {
        Self::with_stream_loader(default_folder_stream_loader())
    }
}

impl FolderScrubHub {
    pub fn with_loader(loader: FolderLoader) -> Self {
        Self::with_stream_loader(Arc::new(move |paths, cancel, _| loader(paths, cancel)))
    }

    fn with_stream_loader(loader: FolderStreamLoader) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                cache: FolderStripCache::default(),
                partial: None,
                hovered: None,
                hover_fraction: 0.0,
                pending_pointer: None,
                shown: None,
                job: None,
                last_wheel: None,
                epoch: 0,
            })),
            loader,
            worker: FolderWorker::new(),
            waker: Arc::new(Mutex::new(None)),
            dirty: Arc::new(AtomicU64::new(0)),
            display: Pixels::new(),
            progress: Live::new(0.0),
            visible: Live::new(0.0),
        }
    }

    pub fn set_waker(&self, waker: Waker) {
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        self.dirty.fetch_add(1, Ordering::AcqRel);
        let waker = self.waker.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    pub fn take_dirty(&self, seen: &mut u64) -> bool {
        let now = self.dirty.load(Ordering::Acquire);
        let changed = now != *seen;
        *seen = now;
        changed
    }

    pub fn hovered(&self) -> Option<FolderId> {
        self.lock().hovered
    }

    pub fn has_strip(&self, id: FolderId) -> bool {
        self.lock().cache.contains(id)
    }

    /// Starts scrubbing folder `id`, resolving its preview paths off the UI thread.
    pub fn hover_enter_async(
        &self,
        id: FolderId,
        resolve_paths: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    ) {
        self.enter_with_source(id, PathsSource::Resolve(resolve_paths));
    }

    /// Starts scrubbing folder `id` with an already-resolved list of preview paths.
    pub fn hover_enter_paths(&self, id: FolderId, paths: Vec<PathBuf>) {
        self.enter_with_source(id, PathsSource::Ready(paths));
    }

    fn enter_with_source(&self, id: FolderId, source: PathsSource) {
        let mut inner = self.lock();
        if inner
            .last_wheel
            .is_some_and(|at| at.elapsed() < FOLDER_SCROLL_QUIET)
        {
            return;
        }
        let same = inner.hovered == Some(id);
        let pending_frac = match inner.pending_pointer.take() {
            Some((pid, frac)) if pid == id => Some(frac),
            _ => None,
        };
        inner.hovered = Some(id);
        if let Some(frac) = pending_frac {
            inner.hover_fraction = frac;
        } else if !same {
            inner.hover_fraction = 0.0;
        }
        if !same {
            inner.partial = None;
        }
        inner.shown = None;
        self.progress.set(inner.hover_fraction);
        if inner.cache.contains(id) {
            self.show_hover_frame(&mut inner);
            drop(inner);
            self.wake();
            return;
        }
        if inner.partial.as_ref().is_some_and(|(pid, _)| *pid == id) {
            self.show_hover_frame(&mut inner);
        } else {
            self.visible.set(0.0);
        }
        if let Some(job) = inner.job.as_ref() {
            if job.id == id {
                return;
            }
            job.cancel.store(true, Ordering::Release);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let epoch = inner.epoch;
        inner.job = Some(Job {
            id,
            cancel: Arc::clone(&cancel),
        });
        drop(inner);
        self.worker.submit(
            self,
            QueuedTask {
                id,
                epoch,
                cancel,
                source,
            },
        );
    }

    /// Updates the scrubbed frame as the pointer moves across folder card `id` (`x` of `w`).
    /// Never triggers a view rebuild.
    pub fn pointer(&self, id: FolderId, x: f32, w: f32) {
        let frac = fraction(x, w);
        let mut inner = self.lock();
        if inner.hovered != Some(id) {
            inner.pending_pointer = Some((id, frac));
            return;
        }
        inner.hover_fraction = frac;
        self.progress.set(frac);
        self.show_hover_frame(&mut inner);
    }

    /// Cancels scrubbing for folder `id` and restores its resting cover.
    pub fn leave(&self, id: FolderId) {
        let mut inner = self.lock();
        if inner.pending_pointer.is_some_and(|(pid, _)| pid == id) {
            inner.pending_pointer = None;
        }
        if inner.hovered != Some(id) {
            return;
        }
        self.clear_hover(&mut inner);
    }

    /// Drops any active hover on scroll and suppresses new hovers briefly.
    pub fn note_wheel(&self) {
        let mut inner = self.lock();
        inner.last_wheel = Some(Instant::now());
        if inner.hovered.is_some() {
            self.clear_hover(&mut inner);
        }
    }

    /// Cancels any active hover/job and clears all cached folder preview strips (called on lock,
    /// folder re-lock, and library switch so locked pixels never linger).
    pub fn clear_all(&self) {
        let mut inner = self.lock();
        inner.epoch = inner.epoch.wrapping_add(1);
        inner.pending_pointer = None;
        if let Some(job) = inner.job.take() {
            job.cancel.store(true, Ordering::Release);
        }
        inner.cache.clear();
        inner.partial = None;
        self.clear_hover(&mut inner);
        self.display.set_shared(1, 1, Arc::from([0u8, 0, 0, 0]));
    }

    fn clear_hover(&self, inner: &mut Inner) {
        if let (Some(hovered), Some(job)) = (inner.hovered, inner.job.as_ref())
            && job.id == hovered
        {
            job.cancel.store(true, Ordering::Release);
            inner.job = None;
        }
        inner.hovered = None;
        inner.partial = None;
        inner.shown = None;
        self.visible.set(0.0);
        self.progress.set(0.0);
    }

    fn show_hover_frame(&self, inner: &mut Inner) {
        let Some(id) = inner.hovered else {
            return;
        };
        let frac = inner.hover_fraction;
        let shown = inner.shown;
        let frame_choice = inner
            .cache
            .get(id)
            .or_else(|| {
                inner
                    .partial
                    .as_ref()
                    .filter(|(pid, _)| *pid == id)
                    .map(|(_, s)| s)
            })
            .filter(|s| !s.is_empty())
            .and_then(|strip| {
                let idx = frame_index(frac, 1.0, strip.len());
                strip
                    .frames
                    .get(idx)
                    .map(|f| (idx, f.width, f.height, Arc::clone(&f.rgba)))
            });
        let Some((idx, width, height, rgba)) = frame_choice else {
            self.visible.set(0.0);
            return;
        };
        if shown != Some((id, idx)) {
            self.display.set_shared(width, height, rgba);
            inner.shown = Some((id, idx));
        }
        self.visible.set(1.0);
    }

    fn update_partial_strip(
        &self,
        id: FolderId,
        epoch: u64,
        cancel: &Arc<AtomicBool>,
        strip: ScrubStrip,
    ) {
        if strip.is_empty() || cancel.load(Ordering::Acquire) {
            return;
        }
        let mut inner = self.lock();
        if inner.epoch != epoch || cancel.load(Ordering::Acquire) {
            return;
        }
        let owns = inner
            .job
            .as_ref()
            .is_some_and(|j| j.id == id && Arc::ptr_eq(&j.cancel, cancel));
        if !owns {
            return;
        }
        inner.partial = Some((id, strip));
        inner.shown = None;
        if inner.hovered == Some(id) {
            self.show_hover_frame(&mut inner);
        }
        drop(inner);
        self.wake();
    }

    fn finish_job(
        &self,
        id: FolderId,
        epoch: u64,
        cancel: &Arc<AtomicBool>,
        strip: Option<ScrubStrip>,
    ) {
        let mut inner = self.lock();
        let owns = inner
            .job
            .as_ref()
            .is_some_and(|j| j.id == id && Arc::ptr_eq(&j.cancel, cancel));
        if owns {
            inner.job = None;
            if inner.partial.as_ref().is_some_and(|(pid, _)| *pid == id) {
                inner.partial = None;
            }
        }
        if inner.epoch != epoch || cancel.load(Ordering::Acquire) {
            return;
        }
        if let Some(strip) = strip.filter(|s| !s.is_empty()) {
            inner.cache.insert(id, strip);
            inner.shown = None;
            if inner.hovered == Some(id) {
                self.show_hover_frame(&mut inner);
            }
            drop(inner);
            self.wake();
        } else if owns && inner.hovered == Some(id) && !inner.cache.contains(id) {
            self.clear_hover(&mut inner);
            drop(inner);
            self.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_strip(count: usize, base: u8) -> ScrubStrip {
        let frames = (0..count)
            .map(|i| ScrubFrameData {
                width: 2,
                height: 2,
                rgba: vec![base + i as u8; 16].into(),
            })
            .collect();
        ScrubStrip { frames }
    }

    fn wait_for(mut cond: impl FnMut() -> bool) {
        for _ in 0..400 {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("folder scrub condition timed out");
    }

    #[test]
    fn folder_scrub_preserves_pre_dwell_pointer_and_scrubs_frames() {
        let hub = FolderScrubHub::with_loader(Arc::new(|paths, _| test_strip(paths.len(), 20)));
        let id = FolderId(7);
        hub.pointer(id, 50.0, 100.0);
        hub.hover_enter_paths(
            id,
            vec![
                PathBuf::from("a.jpg"),
                PathBuf::from("b.jpg"),
                PathBuf::from("c.jpg"),
                PathBuf::from("d.jpg"),
            ],
        );
        wait_for(|| hub.has_strip(id));
        wait_for(|| hub.visible.get() == 1.0);
        assert!((hub.progress.get() - 0.5).abs() < 0.01);
        assert_eq!(hub.display.rgba()[0], 21);

        hub.pointer(id, 99.0, 100.0);
        assert_eq!(hub.display.rgba()[0], 22);
        hub.pointer(id, 100.0, 100.0);
        assert_eq!(hub.display.rgba()[0], 23);

        hub.leave(id);
        assert_eq!(hub.hovered(), None);
        assert_eq!(hub.visible.get(), 0.0);
    }

    #[test]
    fn clear_all_purges_cache_and_drops_hover() {
        let hub = FolderScrubHub::with_loader(Arc::new(|paths, _| test_strip(paths.len(), 10)));
        let id = FolderId(9);
        hub.hover_enter_paths(id, vec![PathBuf::from("x.jpg"), PathBuf::from("y.jpg")]);
        wait_for(|| hub.has_strip(id));
        hub.clear_all();
        assert!(!hub.has_strip(id));
        assert_eq!(hub.hovered(), None);
        assert_eq!(hub.visible.get(), 0.0);
    }

    #[test]
    fn partial_strip_displays_immediately_and_cancelling_never_poisons_cache() {
        use std::sync::mpsc;
        let (started_tx, started_rx) = mpsc::channel::<u32>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let calls = Arc::new(AtomicU64::new(0));
        let calls_worker = Arc::clone(&calls);
        let hub = FolderScrubHub::with_loader(Arc::new(move |paths, cancel| {
            let n = calls_worker.fetch_add(1, Ordering::SeqCst) as u32 + 1;
            let _ = started_tx.send(n);
            if n == 1 {
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                if cancel.load(Ordering::Acquire) {
                    return ScrubStrip { frames: Vec::new() };
                }
            }
            test_strip(paths.len(), 40)
        }));

        let id = FolderId(11);
        let paths = vec![
            PathBuf::from("1.jpg"),
            PathBuf::from("2.jpg"),
            PathBuf::from("3.jpg"),
            PathBuf::from("4.jpg"),
        ];
        hub.hover_enter_paths(id, paths.clone());
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        let (epoch, cancel) = {
            let inner = hub.lock();
            (inner.epoch, Arc::clone(&inner.job.as_ref().unwrap().cancel))
        };
        hub.update_partial_strip(id, epoch, &cancel, test_strip(1, 77));
        assert_eq!(hub.visible.get(), 1.0, "partial strip is visible at once");
        assert_eq!(hub.display.rgba()[0], 77);
        assert!(
            !hub.has_strip(id),
            "partial strip must stay transient and never populate the LRU cache"
        );

        hub.leave(id);
        let _ = release_tx.send(());
        assert_eq!(hub.visible.get(), 0.0);
        assert!(
            !hub.has_strip(id),
            "leaving mid-partial must not leave a 1-frame strip cached"
        );

        hub.hover_enter_paths(id, paths);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        wait_for(|| hub.has_strip(id));
        hub.pointer(id, 100.0, 100.0);
        assert_eq!(
            hub.display.rgba()[0],
            43,
            "re-hovering extracts the full 4-frame strip"
        );
    }
}
