//! Muted video hover-scrub on grid cards and real frame previews in the viewer.
//!
//! Hovering a video card for ~25 ms (Rune's delayed hover) extracts a strip of
//! [`SCRUB_FRAMES`] evenly spaced still frames off the UI thread and then maps the pointer's
//! horizontal position over the card to one of them. Nothing plays and nothing is audible: the
//! "video" is a handful of cached stills.
//!
//! * **Windows / macOS** decode the strip natively through `rune::Thumbnails` (Media Foundation /
//!   AVFoundation, nearest-keyframe, 320 px).
//! * **Linux**, or any native failure, falls back to `ffmpeg` through `phoenix-media` when it is
//!   on `PATH`; without it the card simply keeps its poster (never a crash, never a retry loop).
//!
//! Pointer moves only touch a shared [`rune::Pixels`] handle and a few [`rune::Live`] values, so
//! scrubbing across a card never rebuilds the grid. At most one extraction per slot (grid hover, viewer) runs at a time;
//! hovering away (or scrolling the wheel) cancels it; the viewer preview has its own slot. Finished strips live in a small
//! byte-budgeted LRU ([`StripCache`]: 20 videos / 32 MB).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use phoenix_core::ItemId;
use phoenix_media::video::VideoPipeline;
use rune::{Live, Pixels, Waker};

/// Frames per strip.
pub const SCRUB_FRAMES: usize = 16;
/// Longest edge of a strip frame in pixels.
pub const SCRUB_MAX_EDGE: u32 = 320;
/// How long the pointer must rest on a card before extraction starts.
pub const HOVER_DWELL: Duration = Duration::from_millis(25);
/// A hover that arrives within this long of a wheel tick is ignored (the grid is scrolling).
/// Shorter than [`HOVER_DWELL`] on purpose: a card that scrolls under a stationary pointer
/// restarts its dwell, so by the time that hover fires the quiet window has always passed and
/// the card starts scrubbing instead of being swallowed.
pub const SCROLL_QUIET: Duration = Duration::from_millis(20);
const _: () = assert!(SCROLL_QUIET.as_millis() < HOVER_DWELL.as_millis());
/// How often the UI is woken while a clip plays in the viewer, so the transport and the preview
/// frame advance even when nothing else is repainting (about 15 Hz).
pub const PLAYBACK_TICK: Duration = Duration::from_millis(66);
/// Most strips kept.
pub const CACHE_MAX_VIDEOS: usize = 20;
/// Byte budget of the strip cache.
pub const CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// One strip frame: shared straight-alpha RGBA8 pixels.
#[derive(Debug, Clone)]
pub struct ScrubFrameData {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

/// The cached stills of one video, earliest first.
#[derive(Debug, Clone, Default)]
pub struct ScrubStrip {
    pub frames: Vec<ScrubFrameData>,
}

impl ScrubStrip {
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Resident size of the pixel data.
    pub fn bytes(&self) -> usize {
        self.frames.iter().map(|f| f.rgba.len()).sum()
    }
}

/// The pointer's fraction across a card: `x / w`, clamped to `0.0..=1.0` (`0.0` for a degenerate
/// width or a non-finite position).
pub fn fraction(x: f32, w: f32) -> f32 {
    if !x.is_finite() || !w.is_finite() || w <= 0.0 {
        return 0.0;
    }
    (x / w).clamp(0.0, 1.0)
}

/// The strip frame under a pointer at `x` over a card `w` wide: `floor(t * (n - 1))` with
/// `t = clamp(x / w, 0, 1)`, so the left edge shows the first frame and the right edge the last.
pub fn frame_index(x: f32, w: f32, frames: usize) -> usize {
    if frames <= 1 {
        return 0;
    }
    let t = f64::from(fraction(x, w));
    ((t * (frames - 1) as f64).floor() as usize).min(frames - 1)
}

/// Byte-budgeted LRU of strips by item id.
#[derive(Debug)]
pub struct StripCache {
    entries: HashMap<ItemId, (ScrubStrip, u64)>,
    bytes: usize,
    tick: u64,
    max_videos: usize,
    max_bytes: usize,
}

impl Default for StripCache {
    fn default() -> Self {
        Self::with_limits(CACHE_MAX_VIDEOS, CACHE_MAX_BYTES)
    }
}

impl StripCache {
    pub fn with_limits(max_videos: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            tick: 0,
            max_videos: max_videos.max(1),
            max_bytes,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn contains(&self, id: ItemId) -> bool {
        self.entries.contains_key(&id)
    }

    /// The strip for `id`, marking it most recently used.
    pub fn get(&mut self, id: ItemId) -> Option<&ScrubStrip> {
        self.tick += 1;
        let tick = self.tick;
        let (strip, stamp) = self.entries.get_mut(&id)?;
        *stamp = tick;
        Some(strip)
    }

    /// Stores `strip`, evicting least-recently-used strips until the video count and the byte
    /// budget hold again (the strip just inserted is the last to go).
    pub fn insert(&mut self, id: ItemId, strip: ScrubStrip) {
        self.tick += 1;
        if let Some((old, _)) = self.entries.remove(&id) {
            self.bytes -= old.bytes();
        }
        self.bytes += strip.bytes();
        self.entries.insert(id, (strip, self.tick));
        while self.entries.len() > self.max_videos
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
}

/// What an extraction is asked to do.
#[derive(Debug, Clone)]
pub struct ExtractRequest {
    pub path: PathBuf,
    pub duration_ms: u64,
    /// Set when the strip is no longer wanted (the pointer left, a newer job replaced it).
    pub cancel: Arc<AtomicBool>,
}

impl ExtractRequest {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
}

/// Why no strip came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtractError {
    /// Cancelled on purpose; nothing to report.
    Cancelled,
    /// Extraction took too long or duration could not be probed yet; transient so hovering again
    /// may retry instead of blacklisting the clip for the rest of the session.
    TimedOut,
    /// No decoder is available (no `ffmpeg`): the card keeps its poster, and the app stops asking.
    Unavailable,
    /// This file could not be decoded.
    Failed(String),
}

/// Status toast shown once when video scrubbing cannot run because `ffmpeg` is missing.
pub const MISSING_FFMPEG_TOAST: &str = "Video preview scrubbing needs ffmpeg on the PATH";

/// Produces a strip for a request. Runs on a worker thread.
pub type Extractor = Arc<dyn Fn(&ExtractRequest) -> Result<ScrubStrip, ExtractError> + Send + Sync>;

type StreamExtractor = Arc<
    dyn Fn(&ExtractRequest, &dyn Fn(ScrubStrip)) -> Result<ScrubStrip, ExtractError> + Send + Sync,
>;

/// Probes a video's duration off the UI thread when SQLite does not have `duration_ms` yet.
fn probe_duration_ms(path: &Path) -> Option<u64> {
    if phoenix_media::video::ffmpeg_available()
        && let Ok(meta) = phoenix_media::video::FfmpegVideoPipeline::new().probe(path)
        && meta.duration_ms > 0
    {
        return Some(meta.duration_ms);
    }
    None
}

/// The platform extractor: native `rune::Thumbnails` on Windows/macOS, `ffmpeg` elsewhere and as
/// the fallback when the native decoder fails for a file.
#[cfg(test)]
pub fn default_extractor() -> Extractor {
    Arc::new(|request| run_default_extractor(request, &|_| {}))
}

fn default_stream_extractor() -> StreamExtractor {
    Arc::new(|request, on_progress| run_default_extractor(request, on_progress))
}

fn run_default_extractor(
    request: &ExtractRequest,
    on_progress: &dyn Fn(ScrubStrip),
) -> Result<ScrubStrip, ExtractError> {
    let probed_request;
    let request = if request.duration_ms == 0 {
        if request.cancelled() {
            return Err(ExtractError::Cancelled);
        }
        let Some(ms) = probe_duration_ms(&request.path) else {
            return Err(ExtractError::TimedOut);
        };
        probed_request = ExtractRequest {
            path: request.path.clone(),
            duration_ms: ms,
            cancel: Arc::clone(&request.cancel),
        };
        &probed_request
    } else {
        request
    };
    #[cfg(any(windows, target_os = "macos"))]
    match native_extract(request, on_progress) {
        Ok(strip) => return Ok(strip),
        Err(failure) => {
            if let Some(outcome) =
                native_failure_outcome(failure, phoenix_media::video::ffmpeg_available())
            {
                return Err(outcome);
            }
            // A per-file native failure with ffmpeg on PATH: try ffmpeg below.
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = on_progress;
    ffmpeg_extract(request)
}

/// What a failed native decode means. `None` means "try ffmpeg"; `Some(error)` is the final
/// answer. A native failure is about this *file* (an MKV Media Foundation cannot open): without
/// `ffmpeg` it stays a per-file [`ExtractError::Failed`], never the app-wide
/// [`ExtractError::Unavailable`] that would switch hover-scrub off for every other video.
#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn native_failure_outcome(failure: ExtractError, ffmpeg_present: bool) -> Option<ExtractError> {
    match failure {
        ExtractError::Cancelled => Some(ExtractError::Cancelled),
        ExtractError::TimedOut => Some(ExtractError::TimedOut),
        other if !ffmpeg_present => Some(match other {
            ExtractError::Unavailable => ExtractError::Failed("native decoder unavailable".into()),
            failed => failed,
        }),
        _ => None,
    }
}

/// Fills the slots that failed to decode with the nearest decoded frame (the one before it,
/// else the first decoded one), so a partly decodable clip still scrubs across its whole length.
/// `None` when no slot decoded at all.
#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
fn fill_gaps(slots: Vec<Option<ScrubFrameData>>) -> Option<Vec<ScrubFrameData>> {
    phoenix_media::video::fill_gaps(slots)
}

/// Hard upper bound for a native AVFoundation / Media Foundation scrub batch so a corrupt or
/// stalled clip can never hang the worker thread forever.
#[cfg(any(windows, target_os = "macos"))]
const NATIVE_EXTRACT_TIMEOUT: Duration = Duration::from_secs(15);

/// Media Foundation / AVFoundation through Rune: 16 stills at 320 px using fast keyframe seeking
/// (`NearestKeyframe`), streaming progressive strips to the UI as soon as the first frame decodes
/// so hover-scrub activates immediately instead of waiting for all 16 frames to finish.
#[cfg(any(windows, target_os = "macos"))]
fn native_extract(
    request: &ExtractRequest,
    on_progress: &dyn Fn(ScrubStrip),
) -> Result<ScrubStrip, ExtractError> {
    let started = Instant::now();
    let times = phoenix_media::video::scrub_times(request.duration_ms, SCRUB_FRAMES);
    let batch = rune::Thumbnails::request(request.path.clone())
        .times(times)
        .max_size(SCRUB_MAX_EDGE)
        .precision(rune::ThumbnailPrecision::NearestKeyframe)
        .start();
    let slot_count = batch.frames().len();
    let mut slots: Vec<Option<ScrubFrameData>> = vec![None; slot_count];
    let mut decoded_count = 0usize;
    let mut last_published = 0usize;

    let collect_ready = |slots: &mut [Option<ScrubFrameData>], decoded_count: &mut usize| {
        for (i, slot) in batch.frames().iter().enumerate() {
            if slots[i].is_none()
                && slot.is_ready()
                && let Some((width, height, rgba)) = slot.pixels().to_rgba()
            {
                slots[i] = Some(ScrubFrameData {
                    width,
                    height,
                    rgba: rgba.into(),
                });
                *decoded_count += 1;
            }
        }
    };

    while !batch.is_done() {
        if request.cancelled() {
            batch.cancel();
            return Err(ExtractError::Cancelled);
        }
        if started.elapsed() > NATIVE_EXTRACT_TIMEOUT {
            batch.cancel();
            return Err(ExtractError::TimedOut);
        }
        collect_ready(&mut slots, &mut decoded_count);
        if decoded_count > last_published
            && (last_published == 0 || decoded_count.saturating_sub(last_published) >= 2)
        {
            last_published = decoded_count;
            if let Some(frames) = fill_gaps(slots.clone()) {
                on_progress(ScrubStrip { frames });
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    collect_ready(&mut slots, &mut decoded_count);
    let mut first_error = None;
    for (i, slot) in batch.frames().iter().enumerate() {
        if slots[i].is_none() && first_error.is_none() {
            first_error = Some(slot.error().unwrap_or("frame not decoded").to_string());
        }
    }
    // Keep what decoded; only a clip with no decodable frame at all is a failure.
    match fill_gaps(slots) {
        Some(frames) => Ok(ScrubStrip { frames }),
        None => Err(ExtractError::Failed(
            first_error.unwrap_or_else(|| "no frames".into()),
        )),
    }
}

/// `ffmpeg` through `phoenix-media`, only when it is on `PATH`.
fn ffmpeg_extract(request: &ExtractRequest) -> Result<ScrubStrip, ExtractError> {
    if !phoenix_media::video::ffmpeg_available() {
        return Err(ExtractError::Unavailable);
    }
    let pipeline = phoenix_media::video::FfmpegVideoPipeline::new();
    match pipeline.extract_scrub_frames(
        &request.path,
        request.duration_ms,
        SCRUB_FRAMES,
        SCRUB_MAX_EDGE,
        &|| request.cancelled(),
    ) {
        Ok(frames) => Ok(ScrubStrip {
            frames: frames
                .into_iter()
                .map(|f| ScrubFrameData {
                    width: f.width,
                    height: f.height,
                    rgba: f.rgba.into(),
                })
                .collect(),
        }),
        Err(_) if request.cancelled() => Err(ExtractError::Cancelled),
        Err(phoenix_core::PhoenixError::Unsupported(_)) => Err(ExtractError::Unavailable),
        Err(error) => Err(ExtractError::Failed(error.to_string())),
    }
}

struct Job {
    id: ItemId,
    cancel: Arc<AtomicBool>,
}

/// Which extraction a job belongs to. The grid hover and the viewer preview each own one slot,
/// so hovering away in the grid never cancels the viewer's extraction (and vice versa).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Grid,
    Viewer,
}

struct Inner {
    cache: StripCache,
    /// Transient in-flight partial strip for the grid hover slot (never inserted into the LRU
    /// `cache`, so leaving or cancelling mid-decode never poisons `cache` with a 1-frame strip).
    partial: Option<(ItemId, ScrubStrip)>,
    /// Transient in-flight partial strip for the viewer slot.
    viewer_partial: Option<(ItemId, ScrubStrip)>,
    /// The video card the pointer rests on (after the dwell).
    hovered: Option<ItemId>,
    /// Pointer fraction across the hovered card.
    hover_fraction: f32,
    /// Latest pointer fraction observed on a card before its hover dwell completed, so once the
    /// dwell fires the scrub immediately jumps to the live cursor position instead of frame 0.
    pending_pointer: Option<(ItemId, f32)>,
    /// Frame currently written into [`ScrubHub::display`].
    shown: Option<(ItemId, usize)>,
    /// The grid hover's extraction in flight.
    job: Option<Job>,
    /// The viewer preview's extraction in flight.
    viewer_job: Option<Job>,
    last_wheel: Option<Instant>,
    /// No decoder at all (no `ffmpeg` and no native backend): stop trying until one appears.
    retry_decoder_at: Option<Instant>,
    /// Pending one-time notification waiting for the UI to surface a status toast.
    pending_unavailable_notice: bool,
    /// Items whose file could not be decoded: not retried this session.
    failed: HashSet<ItemId>,
    viewer_item: Option<ItemId>,
    viewer_fraction: f32,
    viewer_shown: Option<(ItemId, usize)>,
}

/// One queued extraction task for a single bounded slot worker (latest job wins).
struct QueuedTask {
    id: ItemId,
    duration_ms: u64,
    cancel: Arc<AtomicBool>,
    path_source: PathSource,
}

enum PathSource {
    Ready(PathBuf),
    Resolve(Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>),
}

/// Maximum concurrent threads per slot (1 active + 1 overlapping while a cancelled job unwinds).
const MAX_SLOT_WORKERS: usize = 2;

/// Bounded worker pool per slot (Grid / Viewer): at most [`MAX_SLOT_WORKERS`] OS threads per slot
/// ever run so rapid hovering cannot spawn thread storms, yet a newly hovered clip starts
/// immediately even while a cancelled extraction is winding down. Workers idle out after 5s.
struct SlotWorker {
    state: Mutex<SlotWorkerState>,
    wake: Condvar,
}

#[derive(Default)]
struct SlotWorkerState {
    pending: Option<QueuedTask>,
    /// Total worker threads currently alive for this slot.
    workers: usize,
    /// Workers currently busy executing a task.
    busy: usize,
}

impl SlotWorker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SlotWorkerState::default()),
            wake: Condvar::new(),
        })
    }

    fn submit(self: &Arc<Self>, hub: &ScrubHub, task: QueuedTask) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending = Some(task);
        let should_spawn = st.busy >= st.workers && st.workers < MAX_SLOT_WORKERS;
        if should_spawn {
            st.workers += 1;
        }
        self.wake.notify_one();
        drop(st);
        if should_spawn {
            let worker = Arc::clone(self);
            let hub = hub.clone();
            let spawned = std::thread::Builder::new()
                .name("suzaku-scrub".into())
                .spawn(move || {
                    struct WorkerGuard {
                        worker: Arc<SlotWorker>,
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
                    struct BusyGuard(Arc<SlotWorker>);
                    impl Drop for BusyGuard {
                        fn drop(&mut self) {
                            let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.busy = st.busy.saturating_sub(1);
                        }
                    }
                    let mut worker_guard = WorkerGuard {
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
                                        // Decrement under the same lock before exiting so a concurrent
                                        // `submit()` cannot miss spawning a fresh worker.
                                        st.workers = st.workers.saturating_sub(1);
                                        worker_guard.armed = false;
                                        return;
                                    }
                                }
                            }
                        };
                        let _busy_guard = BusyGuard(Arc::clone(&worker));
                        let task_id = task.id;
                        let task_duration = task.duration_ms;
                        let task_cancel = Arc::clone(&task.cancel);
                        let panicked =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                if task.cancel.load(Ordering::Acquire) {
                                    let dummy = ExtractRequest {
                                        path: PathBuf::new(),
                                        duration_ms: task.duration_ms,
                                        cancel: task.cancel,
                                    };
                                    hub.finish_job(task.id, &dummy, Err(ExtractError::Cancelled));
                                } else if let Some(path) = match task.path_source {
                                    PathSource::Ready(p) => Some(p),
                                    PathSource::Resolve(resolve) => resolve(),
                                } {
                                    let request = ExtractRequest {
                                        path,
                                        duration_ms: task.duration_ms,
                                        cancel: task.cancel,
                                    };
                                    let result = (hub.extractor)(&request, &|partial| {
                                        hub.update_partial_strip(task.id, &request, partial);
                                    });
                                    hub.finish_job(task.id, &request, result);
                                } else {
                                    // Path could not be resolved (e.g. unmounted volume): cancel the
                                    // slot cleanly without blacklisting the item for the whole session.
                                    let dummy = ExtractRequest {
                                        path: PathBuf::new(),
                                        duration_ms: task.duration_ms,
                                        cancel: task.cancel,
                                    };
                                    hub.finish_job(task.id, &dummy, Err(ExtractError::Cancelled));
                                }
                            }))
                            .is_err();
                        if panicked {
                            let dummy = ExtractRequest {
                                path: PathBuf::new(),
                                duration_ms: task_duration,
                                cancel: task_cancel,
                            };
                            hub.finish_job(
                                task_id,
                                &dummy,
                                Err(ExtractError::Failed("extractor panicked".into())),
                            );
                        }
                    }
                });
            if spawned.is_err() {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.workers = st.workers.saturating_sub(1);
            }
        }
    }
}

/// Shared scrub state: the strip cache, the hovered card, and the pixel/live handles the UI
/// draws without rebuilding.
#[derive(Clone)]
pub struct ScrubHub {
    inner: Arc<Mutex<Inner>>,
    extractor: StreamExtractor,
    grid_worker: Arc<SlotWorker>,
    viewer_worker: Arc<SlotWorker>,
    waker: Arc<Mutex<Option<Waker>>>,
    /// Bumped whenever a strip lands or a hover state changes in a way the view must redraw.
    dirty: Arc<AtomicU64>,
    /// The frame drawn over the hovered card.
    pub display: Pixels,
    /// Pointer fraction across the hovered card (drives the 2 px progress bar).
    pub progress: Live<f32>,
    /// Opacity of the scrub overlay: `0` while no frame is ready (the poster shows through).
    pub visible: Live<f32>,
    /// The frame drawn over the viewer's video preview.
    pub viewer_display: Pixels,
    /// The frame shown in the seek bar's hover bubble.
    pub hover_display: Pixels,
    /// A clip is playing in the viewer: the ticker thread keeps waking the UI.
    playing: Arc<AtomicBool>,
    ticker_alive: Arc<AtomicBool>,
}

impl std::fmt::Debug for ScrubHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrubHub")
            .field("hovered", &self.hovered())
            .finish_non_exhaustive()
    }
}

impl Default for ScrubHub {
    fn default() -> Self {
        Self::with_stream_extractor(default_stream_extractor())
    }
}

impl ScrubHub {
    pub fn with_extractor(extractor: Extractor) -> Self {
        Self::with_stream_extractor(Arc::new(move |req, _| extractor(req)))
    }

    fn with_stream_extractor(extractor: StreamExtractor) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                cache: StripCache::default(),
                partial: None,
                viewer_partial: None,
                hovered: None,
                hover_fraction: 0.0,
                pending_pointer: None,
                shown: None,
                job: None,
                viewer_job: None,
                last_wheel: None,
                retry_decoder_at: None,
                pending_unavailable_notice: false,
                failed: HashSet::new(),
                viewer_item: None,
                viewer_fraction: 0.0,
                viewer_shown: None,
            })),
            extractor,
            grid_worker: SlotWorker::new(),
            viewer_worker: SlotWorker::new(),
            waker: Arc::new(Mutex::new(None)),
            dirty: Arc::new(AtomicU64::new(0)),
            display: Pixels::new(),
            progress: Live::new(0.0),
            visible: Live::new(0.0),
            viewer_display: Pixels::new(),
            hover_display: Pixels::new(),
            playing: Arc::new(AtomicBool::new(false)),
            ticker_alive: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A clip started or stopped playing in the viewer. While playing, a small thread wakes the
    /// UI at [`PLAYBACK_TICK`], which guarantees the poll hook runs (and advances the transport)
    /// without depending on any other repaint source; it exits as soon as playback stops.
    pub fn set_playing(&self, playing: bool) {
        self.playing.store(playing, Ordering::Release);
        if !playing || self.ticker_alive.swap(true, Ordering::AcqRel) {
            return;
        }
        let playing = Arc::clone(&self.playing);
        let alive = Arc::clone(&self.ticker_alive);
        let waker = Arc::clone(&self.waker);
        std::thread::spawn(move || {
            loop {
                while playing.load(Ordering::Acquire) {
                    std::thread::sleep(PLAYBACK_TICK);
                    let wake = waker.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(wake) = wake {
                        wake();
                    }
                }
                alive.store(false, Ordering::Release);
                // Playback may have restarted between the loop test and the store above.
                if !playing.load(Ordering::Acquire) || alive.swap(true, Ordering::AcqRel) {
                    break;
                }
            }
        });
    }

    /// Whether the playback ticker is currently running.
    pub fn ticker_running(&self) -> bool {
        self.ticker_alive.load(Ordering::Acquire)
    }

    /// Installs the UI waker called when a strip lands.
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

    /// Whether anything changed since `seen` (updated); the poll hook repaints when it did.
    pub fn take_dirty(&self, seen: &mut u64) -> bool {
        let now = self.dirty.load(Ordering::Acquire);
        let changed = now != *seen;
        *seen = now;
        changed
    }

    /// The video card the pointer currently rests on.
    pub fn hovered(&self) -> Option<ItemId> {
        self.lock().hovered
    }

    pub fn has_strip(&self, id: ItemId) -> bool {
        self.lock().cache.contains(id)
    }

    pub fn cached_videos(&self) -> usize {
        self.lock().cache.len()
    }

    /// Whether an extraction is running (grid hover or viewer).
    pub fn job_running(&self) -> bool {
        let inner = self.lock();
        inner.job.is_some() || inner.viewer_job.is_some()
    }

    /// Whether video scrubbing is currently unavailable because no decoder (`ffmpeg`) was found.
    pub fn is_unavailable(&self) -> bool {
        self.lock().retry_decoder_at.is_some()
    }

    /// Consumes the one-time missing-decoder notification flag so the UI can show a single toast
    /// per unavailable transition.
    pub fn take_unavailable_notice(&self) -> bool {
        let mut inner = self.lock();
        std::mem::take(&mut inner.pending_unavailable_notice)
    }

    // Retry on the normal extraction worker. Probing ffmpeg here would block
    // the UI on process creation every time the viewer redraws.
    fn decoder_cooling_down(inner: &Inner) -> bool {
        inner.retry_decoder_at.is_some_and(|at| Instant::now() < at)
    }

    // ── grid cards ──────────────────────────────────────────────────────────────────────

    /// The pointer has rested on video card `id` for the dwell. Ignored while the wheel is
    /// scrolling the grid. When `duration_ms == 0`, the worker probes the file duration off the
    /// UI thread before extracting frames. Starts the (single) extraction unless the strip is
    /// cached.
    pub fn hover_enter(&self, id: ItemId, path: PathBuf, duration_ms: u64) {
        let mut inner = self.lock();
        if Self::decoder_cooling_down(&inner)
            || inner.failed.contains(&id)
            || inner
                .last_wheel
                .is_some_and(|at| at.elapsed() < SCROLL_QUIET)
        {
            return;
        }
        let initial_fraction = match inner.pending_pointer.take() {
            Some((pending_id, frac)) if pending_id == id => frac,
            _ => 0.0,
        };
        inner.hovered = Some(id);
        inner.hover_fraction = initial_fraction;
        inner.shown = None;
        self.visible.set(0.0);
        self.progress.set(initial_fraction);
        if inner.cache.contains(id) {
            self.show_hover_frame(&mut inner);
            drop(inner);
            self.wake();
        } else {
            self.start_job(&mut inner, Slot::Grid, id, path, duration_ms);
        }
    }

    /// The pointer moved over card `id` at `x` of `w`: shows the matching frame and moves the
    /// progress bar. Touches only live values and the shared pixel handle: never a rebuild.
    /// Before the hover dwell finishes, records the live cursor fraction so `hover_enter` starts
    /// right under the pointer instead of snapping to frame 0.
    pub fn pointer(&self, id: ItemId, x: f32, w: f32) {
        let frac = fraction(x, w);
        let mut inner = self.lock();
        if inner.hovered != Some(id) {
            inner.pending_pointer = Some((id, frac));
            return;
        }
        inner.hover_fraction = frac;
        self.progress.set(inner.hover_fraction);
        self.show_hover_frame(&mut inner);
    }

    /// The pointer left card `id`: cancels its extraction and restores the poster at once.
    pub fn leave(&self, id: ItemId) {
        let mut inner = self.lock();
        if inner.pending_pointer.is_some_and(|(pid, _)| pid == id) {
            inner.pending_pointer = None;
        }
        if inner.hovered != Some(id) {
            return;
        }
        self.clear_hover(&mut inner);
    }

    /// A wheel tick scrolled the grid: drop any hover, and ignore new hovers briefly.
    pub fn note_wheel(&self) {
        let mut inner = self.lock();
        inner.last_wheel = Some(Instant::now());
        if inner.hovered.is_some() {
            self.clear_hover(&mut inner);
        }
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
        let fraction = inner.hover_fraction;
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
                let index = frame_index(fraction, 1.0, strip.len());
                strip
                    .frames
                    .get(index)
                    .map(|f| (index, f.width, f.height, Arc::clone(&f.rgba)))
            });
        let Some((index, width, height, rgba)) = frame_choice else {
            return;
        };
        if shown != Some((id, index)) {
            self.display.set_shared(width, height, rgba);
            inner.shown = Some((id, index));
        }
        self.visible.set(1.0);
    }

    // ── extraction ──────────────────────────────────────────────────────────────────────

    /// Like [`Self::hover_enter`], but resolves the media path asynchronously on the scrub
    /// worker thread so hovering a video card never touches disk or DB locks on the UI thread.
    pub fn hover_enter_async(
        &self,
        id: ItemId,
        duration_ms: u64,
        resolve_path: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    ) {
        let mut inner = self.lock();
        if inner
            .last_wheel
            .is_some_and(|at| at.elapsed() < SCROLL_QUIET)
        {
            return;
        }
        if Self::decoder_cooling_down(&inner) || inner.failed.contains(&id) {
            return;
        }
        let same_card = inner.hovered == Some(id);
        let pending_frac = match inner.pending_pointer.take() {
            Some((pending_id, frac)) if pending_id == id => Some(frac),
            _ => None,
        };
        inner.hovered = Some(id);
        if let Some(frac) = pending_frac {
            inner.hover_fraction = frac;
        } else if !same_card {
            inner.hover_fraction = 0.0;
        }
        inner.shown = None;
        self.progress.set(inner.hover_fraction);
        if inner.cache.contains(id) {
            self.show_hover_frame(&mut inner);
            drop(inner);
            self.wake();
            return;
        }
        self.visible.set(0.0);
        self.start_job_source(
            &mut inner,
            Slot::Grid,
            id,
            PathSource::Resolve(resolve_path),
            duration_ms,
        );
    }

    /// Starts extracting `id` in `slot` unless it is cached, already running there, or a decode
    /// already failed. A slot runs one job on a single bounded worker thread: a request for
    /// another item cancels that slot's current job (never the other slot's).
    fn start_job(
        &self,
        inner: &mut Inner,
        slot: Slot,
        id: ItemId,
        path: PathBuf,
        duration_ms: u64,
    ) {
        self.start_job_source(inner, slot, id, PathSource::Ready(path), duration_ms);
    }

    fn start_job_source(
        &self,
        inner: &mut Inner,
        slot: Slot,
        id: ItemId,
        path_source: PathSource,
        duration_ms: u64,
    ) {
        if inner.cache.contains(id) || inner.failed.contains(&id) {
            return;
        }
        let current = match slot {
            Slot::Grid => &mut inner.job,
            Slot::Viewer => &mut inner.viewer_job,
        };
        if let Some(job) = current.as_ref() {
            if job.id == id {
                return;
            }
            job.cancel.store(true, Ordering::Release);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        *current = Some(Job {
            id,
            cancel: Arc::clone(&cancel),
        });
        let worker = match slot {
            Slot::Grid => &self.grid_worker,
            Slot::Viewer => &self.viewer_worker,
        };
        worker.submit(
            self,
            QueuedTask {
                id,
                duration_ms,
                cancel,
                path_source,
            },
        );
    }

    fn update_partial_strip(&self, id: ItemId, request: &ExtractRequest, strip: ScrubStrip) {
        if strip.is_empty() || request.cancelled() {
            return;
        }
        let mut inner = self.lock();
        let owns = |job: &Option<Job>| {
            job.as_ref()
                .is_some_and(|job| job.id == id && Arc::ptr_eq(&job.cancel, &request.cancel))
        };
        let owns_grid = owns(&inner.job);
        let owns_viewer = owns(&inner.viewer_job);
        if !owns_grid && !owns_viewer {
            return;
        }
        inner.retry_decoder_at = None;
        inner.pending_unavailable_notice = false;
        if owns_grid {
            inner.partial = Some((id, strip.clone()));
            inner.shown = None;
            if inner.hovered == Some(id) {
                self.show_hover_frame(&mut inner);
            }
        }
        if owns_viewer {
            inner.viewer_partial = Some((id, strip));
            inner.viewer_shown = None;
            if inner.viewer_item == Some(id) {
                self.show_viewer_frame(&mut inner);
            }
        }
        drop(inner);
        self.wake();
    }

    fn finish_job(
        &self,
        id: ItemId,
        request: &ExtractRequest,
        result: Result<ScrubStrip, ExtractError>,
    ) {
        let mut inner = self.lock();
        // Frees whichever slot this job owned; `false` when it was superseded or cancelled and
        // another job (or nothing) owns the slot now.
        let owns = |job: &Option<Job>| {
            job.as_ref()
                .is_some_and(|job| job.id == id && Arc::ptr_eq(&job.cancel, &request.cancel))
        };
        let mut still_current = false;
        if owns(&inner.job) {
            inner.job = None;
            if inner.partial.as_ref().is_some_and(|(pid, _)| *pid == id) {
                inner.partial = None;
            }
            still_current = true;
        }
        if owns(&inner.viewer_job) {
            inner.viewer_job = None;
            if inner
                .viewer_partial
                .as_ref()
                .is_some_and(|(pid, _)| *pid == id)
            {
                inner.viewer_partial = None;
            }
            still_current = true;
        }
        match result {
            Ok(strip) if !strip.is_empty() => {
                inner.retry_decoder_at = None;
                inner.pending_unavailable_notice = false;
                inner.cache.insert(id, strip);
                inner.shown = None;
                inner.viewer_shown = None;
                if inner.hovered == Some(id) {
                    self.show_hover_frame(&mut inner);
                }
                if inner.viewer_item == Some(id) {
                    self.show_viewer_frame(&mut inner);
                }
                drop(inner);
                self.wake();
            }
            Ok(_) => {
                if still_current {
                    inner.failed.insert(id);
                }
            }
            Err(ExtractError::Cancelled) => {}
            Err(ExtractError::TimedOut) => {
                tracing_log("native extract timed out");
                if !still_current {
                    return;
                }
                let was_hovered = inner.hovered == Some(id);
                if was_hovered {
                    self.clear_hover(&mut inner);
                }
                drop(inner);
                if was_hovered {
                    self.wake();
                }
            }
            Err(ExtractError::Unavailable) => {
                // No decoder at all is a fact about the machine, whichever job found it out.
                let newly_unavailable = inner.retry_decoder_at.is_none();
                inner.retry_decoder_at = Some(Instant::now() + Duration::from_secs(5));
                if newly_unavailable {
                    inner.pending_unavailable_notice = true;
                }
                // But a late answer of a superseded job must not clear a newer hover.
                let was_hovered = still_current && inner.hovered == Some(id);
                if was_hovered {
                    self.clear_hover(&mut inner);
                }
                drop(inner);
                if was_hovered || newly_unavailable {
                    self.wake(); // repaint without the (empty) overlay and surface toast/hint
                }
            }
            Err(ExtractError::Failed(reason)) => {
                tracing_log(&reason);
                if !still_current {
                    // A late error from a cancelled / superseded job says nothing about the
                    // newer job for the same item, which is still running.
                    return;
                }
                inner.failed.insert(id);
                let was_hovered = inner.hovered == Some(id);
                if was_hovered {
                    self.clear_hover(&mut inner);
                }
                drop(inner);
                if was_hovered {
                    self.wake();
                }
            }
        }
    }

    // ── viewer ──────────────────────────────────────────────────────────────────────────

    /// The viewer shows video `id`: extract its strip (cached after the first time) and keep
    /// the viewer frame in step with [`Self::viewer_set_fraction`].
    pub fn viewer_open(&self, id: ItemId, path: Option<&Path>, duration_ms: u64) {
        let mut inner = self.lock();
        if inner.viewer_item != Some(id) {
            inner.viewer_item = Some(id);
            inner.viewer_fraction = 0.0;
            inner.viewer_shown = None;
            inner.viewer_partial = None;
        }
        if inner.cache.contains(id) {
            self.show_viewer_frame(&mut inner);
            return;
        }
        if Self::decoder_cooling_down(&inner) {
            return;
        }
        if let Some(path) = path {
            self.start_job(
                &mut inner,
                Slot::Viewer,
                id,
                path.to_path_buf(),
                duration_ms,
            );
        }
    }

    /// The viewer stopped showing a video: clear its state and cancel any in-flight extraction.
    pub fn viewer_close(&self) {
        let mut inner = self.lock();
        inner.viewer_item = None;
        inner.viewer_partial = None;
        inner.viewer_shown = None;
        if let Some(job) = inner.viewer_job.take() {
            job.cancel.store(true, Ordering::Release);
        }
    }

    /// Moves the viewer preview to `fraction` of the clip (scrubbing the timeline, or play
    /// stepping). Returns whether the shown frame changed.
    pub fn viewer_set_fraction(&self, id: ItemId, fraction: f32) -> bool {
        let mut inner = self.lock();
        if inner.viewer_item != Some(id) {
            inner.viewer_item = Some(id);
            inner.viewer_shown = None;
        }
        inner.viewer_fraction = fraction.clamp(0.0, 1.0);
        let before = inner.viewer_shown;
        self.show_viewer_frame(&mut inner);
        inner.viewer_shown != before
    }

    /// Points the seek bar's hover bubble at `fraction` of clip `id`. Returns `false` while the
    /// strip is not cached yet (the bubble then shows only the time).
    pub fn hover_frame(&self, id: ItemId, fraction: f32) -> bool {
        let mut inner = self.lock();
        let Some(strip) = inner.cache.get(id) else {
            return false;
        };
        let index = frame_index(fraction.clamp(0.0, 1.0), 1.0, strip.len());
        match strip.frames.get(index) {
            Some(frame) => {
                self.hover_display
                    .set_shared(frame.width, frame.height, Arc::clone(&frame.rgba));
                true
            }
            None => false,
        }
    }

    /// The viewer frame index currently shown for `id`, if a strip is cached.
    pub fn viewer_frame(&self, id: ItemId) -> Option<usize> {
        let inner = self.lock();
        inner
            .viewer_shown
            .filter(|(shown, _)| *shown == id)
            .map(|(_, index)| index)
    }

    fn show_viewer_frame(&self, inner: &mut Inner) {
        let Some(id) = inner.viewer_item else {
            return;
        };
        let fraction = inner.viewer_fraction;
        let shown = inner.viewer_shown;
        let frame_choice = inner
            .cache
            .get(id)
            .or_else(|| {
                inner
                    .viewer_partial
                    .as_ref()
                    .filter(|(pid, _)| *pid == id)
                    .map(|(_, s)| s)
            })
            .filter(|s| !s.is_empty())
            .and_then(|strip| {
                let index = frame_index(fraction, 1.0, strip.len());
                strip
                    .frames
                    .get(index)
                    .map(|f| (index, f.width, f.height, Arc::clone(&f.rgba)))
            });
        let Some((index, width, height, rgba)) = frame_choice else {
            return;
        };
        if shown != Some((id, index)) {
            self.viewer_display.set_shared(width, height, rgba);
            inner.viewer_shown = Some((id, index));
        }
    }
}

/// Failed decodes are expected (odd containers); note them without alarming the user.
fn tracing_log(reason: &str) {
    if cfg!(debug_assertions) {
        eprintln!("video scrub: {reason}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn strip_of(frames: usize, shade_base: u8) -> ScrubStrip {
        ScrubStrip {
            frames: (0..frames)
                .map(|i| ScrubFrameData {
                    width: 4,
                    height: 2,
                    rgba: vec![shade_base.wrapping_add(i as u8); 4 * 2 * 4].into(),
                })
                .collect(),
        }
    }

    fn wait_for(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition not reached in time");
    }

    fn instant_hub() -> ScrubHub {
        ScrubHub::with_extractor(Arc::new(|_| Ok(strip_of(SCRUB_FRAMES, 10))))
    }

    #[test]
    fn cursor_maps_to_a_frame_by_floor_of_t_times_n_minus_one() {
        let n = SCRUB_FRAMES;
        assert_eq!(frame_index(0.0, 200.0, n), 0);
        assert_eq!(
            frame_index(200.0, 200.0, n),
            n - 1,
            "right edge is the last frame"
        );
        assert_eq!(frame_index(100.0, 200.0, n), 7, "floor(0.5 * 15)");
        assert_eq!(
            frame_index(199.0, 200.0, n),
            14,
            "just short of the edge is still 14"
        );
        assert_eq!(frame_index(-50.0, 200.0, n), 0, "left of the card clamps");
        assert_eq!(
            frame_index(900.0, 200.0, n),
            n - 1,
            "right of the card clamps"
        );
        assert_eq!(
            frame_index(10.0, 0.0, n),
            0,
            "a zero-width card is the first frame"
        );
        assert_eq!(frame_index(f32::NAN, 200.0, n), 0);
        assert_eq!(frame_index(50.0, 200.0, 1), 0);
        assert_eq!(frame_index(50.0, 200.0, 0), 0);
        // Monotonic across the card.
        let mut last = 0;
        for x in 0..=200 {
            let index = frame_index(x as f32, 200.0, n);
            assert!(index >= last && index < n);
            last = index;
        }
        assert_eq!(fraction(50.0, 200.0), 0.25);
        assert_eq!(fraction(-1.0, 200.0), 0.0);
        assert_eq!(fraction(1.0, f32::NAN), 0.0);
    }

    #[test]
    fn cache_evicts_least_recently_used_strips_past_the_video_limit() {
        let mut cache = StripCache::with_limits(3, usize::MAX);
        for id in 1..=3 {
            cache.insert(ItemId(id), strip_of(2, id as u8));
        }
        assert!(
            cache.get(ItemId(1)).is_some(),
            "touch 1: 2 is now the oldest"
        );
        cache.insert(ItemId(4), strip_of(2, 4));
        assert_eq!(cache.len(), 3);
        assert!(!cache.contains(ItemId(2)), "the LRU strip was evicted");
        assert!(
            cache.contains(ItemId(1)) && cache.contains(ItemId(3)) && cache.contains(ItemId(4))
        );
    }

    #[test]
    fn cache_evicts_to_stay_inside_the_byte_budget() {
        let one = strip_of(2, 0).bytes();
        assert_eq!(one, 2 * 4 * 2 * 4);
        let mut cache = StripCache::with_limits(100, one * 2 + one / 2);
        cache.insert(ItemId(1), strip_of(2, 1));
        cache.insert(ItemId(2), strip_of(2, 2));
        assert_eq!((cache.len(), cache.bytes()), (2, one * 2));
        cache.insert(ItemId(3), strip_of(2, 3));
        assert_eq!(cache.len(), 2, "two strips fit the budget, three do not");
        assert!(cache.bytes() <= one * 2 + one / 2);
        assert!(!cache.contains(ItemId(1)) && cache.contains(ItemId(3)));
        // Replacing a strip does not double count it.
        cache.insert(ItemId(3), strip_of(2, 9));
        assert_eq!(cache.bytes(), one * 2);
        // A strip bigger than the whole budget is still kept alone (and nothing else).
        let mut tiny = StripCache::with_limits(100, 1);
        tiny.insert(ItemId(1), strip_of(2, 1));
        tiny.insert(ItemId(2), strip_of(2, 2));
        assert_eq!(tiny.len(), 1);
        assert!(tiny.contains(ItemId(2)));
    }

    #[test]
    fn the_default_cache_holds_twenty_videos_in_thirty_two_megabytes() {
        let mut cache = StripCache::default();
        for id in 0..30 {
            cache.insert(ItemId(id), strip_of(1, 0));
        }
        assert_eq!(cache.len(), CACHE_MAX_VIDEOS);
        assert_eq!(CACHE_MAX_BYTES, 32 * 1024 * 1024);
    }

    #[test]
    fn hovering_extracts_once_then_the_pointer_picks_frames_without_a_rebuild() {
        let calls = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&calls);
        let hub = ScrubHub::with_extractor(Arc::new(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(strip_of(SCRUB_FRAMES, 10))
        }));
        let woke = Arc::new(AtomicU64::new(0));
        let w = Arc::clone(&woke);
        hub.set_waker(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        let id = ItemId(7);
        hub.hover_enter(id, PathBuf::from("clip.mp4"), 60_000);
        assert_eq!(hub.hovered(), Some(id));
        assert_eq!(
            hub.visible.get(),
            0.0,
            "the poster shows until a frame is ready"
        );
        wait_for(|| hub.has_strip(id));
        wait_for(|| hub.visible.get() == 1.0);
        assert!(
            woke.load(Ordering::SeqCst) >= 1,
            "the UI is woken when the strip lands"
        );

        hub.pointer(id, 100.0, 200.0);
        assert_eq!(hub.progress.get(), 0.5);
        assert_eq!(hub.display.size(), (4, 2));
        let middle = hub.display.rgba();
        assert_eq!(middle[0], 10 + 7, "frame floor(0.5 * 15) = 7 is displayed");
        hub.pointer(id, 200.0, 200.0);
        assert_eq!(
            hub.display.rgba()[0],
            10 + 15,
            "right edge shows the last frame"
        );
        hub.pointer(id, 0.0, 200.0);
        assert_eq!(hub.display.rgba()[0], 10);

        // Leaving restores the poster immediately; coming back reuses the cache (no new job).
        hub.leave(id);
        assert_eq!(hub.hovered(), None);
        assert_eq!(hub.visible.get(), 0.0);
        assert_eq!(hub.progress.get(), 0.0);
        hub.hover_enter(id, PathBuf::from("clip.mp4"), 60_000);
        assert_eq!(hub.visible.get(), 1.0, "a cached strip is shown at once");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "extracted exactly once");
    }

    #[test]
    fn only_one_extraction_runs_and_leaving_cancels_it() {
        let (started_tx, started_rx) = mpsc::channel::<ItemId>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let cancelled_seen = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&cancelled_seen);
        let hub = ScrubHub::with_extractor(Arc::new(move |request| {
            let id = ItemId(request.duration_ms as u32);
            let _ = started_tx.send(id);
            // Block until released, then honour cancellation like a real extractor.
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            if request.cancelled() {
                seen.fetch_add(1, Ordering::SeqCst);
                return Err(ExtractError::Cancelled);
            }
            Ok(strip_of(SCRUB_FRAMES, 0))
        }));

        hub.hover_enter(ItemId(1), PathBuf::from("a.mp4"), 1);
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            ItemId(1)
        );
        assert!(hub.job_running());
        // Hovering a second card cancels the first job instead of running two.
        hub.hover_enter(ItemId(2), PathBuf::from("b.mp4"), 2);
        assert_eq!(hub.hovered(), Some(ItemId(2)));
        // Pointer leaves the second card: its job is cancelled too.
        hub.leave(ItemId(2));
        assert!(
            !hub.job_running(),
            "the slot is free the moment the pointer leaves"
        );
        let _ = release_tx.send(());
        let _ = release_tx.send(());
        // Job 1 was already running and observes cancellation; job 2 is either short-circuited
        // before starting on the bounded worker or also observes cancellation.
        wait_for(|| cancelled_seen.load(Ordering::SeqCst) >= 1);
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !hub.has_strip(ItemId(1)) && !hub.has_strip(ItemId(2)),
            "cancelled jobs cache nothing"
        );
    }

    #[test]
    fn wheel_scrolling_cancels_the_hover_and_blocks_new_ones_briefly() {
        let hub = instant_hub();
        hub.hover_enter(ItemId(3), PathBuf::from("c.mp4"), 5_000);
        assert_eq!(hub.hovered(), Some(ItemId(3)));
        hub.note_wheel();
        assert_eq!(hub.hovered(), None, "a wheel tick drops the hover");
        assert_eq!(hub.visible.get(), 0.0);
        hub.hover_enter(ItemId(4), PathBuf::from("d.mp4"), 5_000);
        assert_eq!(
            hub.hovered(),
            None,
            "hovers while the wheel is active are ignored"
        );
        std::thread::sleep(SCROLL_QUIET + Duration::from_millis(30));
        hub.hover_enter(ItemId(4), PathBuf::from("d.mp4"), 5_000);
        assert_eq!(
            hub.hovered(),
            Some(ItemId(4)),
            "scrolling stopped: hovers work again"
        );
    }

    #[test]
    fn a_card_under_a_resting_pointer_scrubs_once_the_scroll_has_gone_quiet() {
        // A card scrolled under a stationary pointer restarts its dwell, so its hover arrives a
        // full HOVER_DWELL after the last wheel tick: that must already be past the quiet window.
        let hub = instant_hub();
        hub.note_wheel();
        std::thread::sleep(HOVER_DWELL);
        hub.hover_enter(ItemId(4), PathBuf::from("d.mp4"), 5_000);
        assert_eq!(
            hub.hovered(),
            Some(ItemId(4)),
            "the hover after a dwell is not swallowed by the scroll quiet window"
        );
    }

    #[test]
    fn a_late_failure_of_a_superseded_job_leaves_the_newer_hover_alone() {
        let (started_tx, started_rx) = mpsc::channel::<u32>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let calls = Arc::new(AtomicU64::new(0));
        let (c, rf) = (Arc::clone(&calls), Arc::clone(&release_rx));
        let hub = ScrubHub::with_extractor(Arc::new(move |request| {
            let n = c.fetch_add(1, Ordering::SeqCst) as u32 + 1;
            let _ = started_tx.send(n);
            if n == 1 {
                // The first job fails late, after it was cancelled and replaced.
                let _ = rf.lock().unwrap().recv_timeout(Duration::from_secs(5));
                return Err(ExtractError::Failed("late error".into()));
            }
            // The second job keeps running until it is cancelled at the end of the test.
            while !request.cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(ExtractError::Cancelled)
        }));
        let id = ItemId(1);
        hub.hover_enter(id, PathBuf::from("a.mp4"), 1_000);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        hub.leave(id);
        hub.hover_enter(id, PathBuf::from("a.mp4"), 1_000);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        release_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            hub.hovered(),
            Some(id),
            "the old job's error must not clear the active hover"
        );
        assert!(hub.job_running(), "the newer job is still the slot's job");
        hub.leave(id);
    }

    #[test]
    fn hovering_away_in_the_grid_never_cancels_the_viewers_extraction() {
        let (started_tx, started_rx) = mpsc::channel::<u32>();
        let viewer_cancelled = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&viewer_cancelled);
        let release = Arc::new(AtomicBool::new(false));
        let rel = Arc::clone(&release);
        let hub = ScrubHub::with_extractor(Arc::new(move |request| {
            // The duration identifies the caller: 1 = grid hover, 2 = viewer.
            let who = request.duration_ms as u32;
            let _ = started_tx.send(who);
            while !rel.load(Ordering::Acquire) && !request.cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            if request.cancelled() {
                if who == 2 {
                    seen.store(true, Ordering::SeqCst);
                }
                return Err(ExtractError::Cancelled);
            }
            Ok(strip_of(SCRUB_FRAMES, 0))
        }));
        hub.viewer_open(ItemId(20), Some(Path::new("viewer.mp4")), 2);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        hub.hover_enter(ItemId(10), PathBuf::from("grid.mp4"), 1);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        // Hover away: only the grid job goes.
        hub.leave(ItemId(10));
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            !viewer_cancelled.load(Ordering::SeqCst),
            "the viewer's job survives the grid hover leaving"
        );
        assert!(hub.job_running());
        release.store(true, Ordering::Release);
        wait_for(|| hub.has_strip(ItemId(20)));
    }

    #[test]
    fn clips_without_a_duration_probe_in_worker_and_fall_back_on_unknown() {
        let seen_duration = Arc::new(AtomicU64::new(999));
        let seen = Arc::clone(&seen_duration);
        let hub = ScrubHub::with_extractor(Arc::new(move |req| {
            seen.store(req.duration_ms, Ordering::SeqCst);
            if req.duration_ms == 0 {
                Err(ExtractError::Failed("unknown duration".into()))
            } else {
                Ok(strip_of(SCRUB_FRAMES, 10))
            }
        }));
        hub.hover_enter(ItemId(5), PathBuf::from("e.mp4"), 0);
        wait_for(|| hub.hovered().is_none());
        assert_eq!(seen_duration.load(Ordering::SeqCst), 0);
        assert_eq!(hub.visible.get(), 0.0);
    }

    #[test]
    fn pre_dwell_pointer_position_is_applied_on_hover_enter() {
        let hub = instant_hub();
        let id = ItemId(12);
        hub.pointer(id, 150.0, 200.0);
        hub.hover_enter(id, PathBuf::from("clip.mp4"), 10_000);
        wait_for(|| hub.has_strip(id));
        wait_for(|| hub.visible.get() == 1.0);
        assert!((hub.progress.get() - 0.75).abs() < 0.01);
        assert_eq!(
            hub.display.rgba()[0],
            10 + frame_index(150.0, 200.0, SCRUB_FRAMES) as u8
        );
    }

    #[test]
    fn timeout_is_transient_and_does_not_blacklist_item() {
        assert_eq!(
            native_failure_outcome(ExtractError::TimedOut, true),
            Some(ExtractError::TimedOut)
        );
        let calls = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&calls);
        let hub = ScrubHub::with_extractor(Arc::new(move |_| {
            let n = c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(ExtractError::TimedOut)
            } else {
                Ok(strip_of(SCRUB_FRAMES, 30))
            }
        }));
        hub.hover_enter(ItemId(77), PathBuf::from("slow.mp4"), 45_000);
        wait_for(|| hub.hovered().is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Hovering again must retry and succeed instead of being permanently blacklisted.
        hub.hover_enter(ItemId(77), PathBuf::from("slow.mp4"), 45_000);
        wait_for(|| hub.has_strip(ItemId(77)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_missing_decoder_falls_back_to_the_poster_during_cooldown() {
        let calls = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&calls);
        let hub = ScrubHub::with_extractor(Arc::new(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
            Err(ExtractError::Unavailable)
        }));
        hub.hover_enter(ItemId(1), PathBuf::from("a.mp4"), 1_000);
        wait_for(|| hub.hovered().is_none());
        assert_eq!(hub.visible.get(), 0.0);
        hub.hover_enter(ItemId(2), PathBuf::from("b.mp4"), 1_000);
        assert_eq!(hub.hovered(), None, "no decoder: no further attempts");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_file_that_cannot_be_decoded_is_not_retried() {
        let calls = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&calls);
        let hub = ScrubHub::with_extractor(Arc::new(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
            Err(ExtractError::Failed("corrupt".into()))
        }));
        hub.hover_enter(ItemId(1), PathBuf::from("a.mp4"), 1_000);
        wait_for(|| hub.hovered().is_none());
        hub.hover_enter(ItemId(1), PathBuf::from("a.mp4"), 1_000);
        assert_eq!(hub.hovered(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_viewer_preview_follows_the_timeline_fraction() {
        let hub = instant_hub();
        let id = ItemId(9);
        hub.viewer_open(id, Some(Path::new("clip.mp4")), 60_000);
        wait_for(|| hub.has_strip(id));
        assert_eq!(
            hub.viewer_frame(id),
            Some(0),
            "a fresh viewer starts on the first frame"
        );
        assert!(hub.viewer_set_fraction(id, 0.5));
        assert_eq!(hub.viewer_frame(id), Some(7));
        assert_eq!(hub.viewer_display.rgba()[0], 10 + 7);
        assert!(
            !hub.viewer_set_fraction(id, 0.51),
            "same frame: no change reported"
        );
        assert!(hub.viewer_set_fraction(id, 1.0));
        assert_eq!(hub.viewer_frame(id), Some(SCRUB_FRAMES - 1));
        assert!(hub.viewer_set_fraction(id, 0.0));
        assert_eq!(hub.viewer_frame(id), Some(0));
        hub.viewer_close();
        assert_eq!(hub.viewer_frame(id), None);
        // Reopening shows the cached strip at once.
        hub.viewer_open(id, None, 60_000);
        assert_eq!(hub.viewer_frame(id), Some(0));
    }

    #[test]
    fn the_viewer_shows_the_poster_when_the_strip_never_arrives() {
        let hub = ScrubHub::with_extractor(Arc::new(|_| Err(ExtractError::Unavailable)));
        let id = ItemId(9);
        hub.viewer_open(id, Some(Path::new("clip.mp4")), 60_000);
        wait_for(|| !hub.job_running());
        assert!(!hub.viewer_set_fraction(id, 0.5));
        assert_eq!(
            hub.viewer_frame(id),
            None,
            "no strip: the preview stays the poster"
        );
    }

    #[test]
    fn take_dirty_reports_a_landed_strip_once() {
        let hub = instant_hub();
        let mut seen = 0;
        assert!(!hub.take_dirty(&mut seen));
        hub.hover_enter(ItemId(1), PathBuf::from("a.mp4"), 1_000);
        wait_for(|| hub.has_strip(ItemId(1)));
        wait_for(|| hub.take_dirty(&mut seen));
        assert!(!hub.take_dirty(&mut seen));
    }

    #[test]
    fn the_real_ffmpeg_extractor_degrades_gracefully() {
        // Whether or not ffmpeg exists here, a missing file never panics and never claims success.
        let request = ExtractRequest {
            path: PathBuf::from("/nonexistent/phoenix/clip.mp4"),
            duration_ms: 4_000,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let result = default_extractor()(&request);
        assert!(
            matches!(
                result,
                Err(ExtractError::Unavailable | ExtractError::Failed(_))
            ),
            "{result:?}"
        );
        request.cancel.store(true, Ordering::Release);
        let cancelled = default_extractor()(&request);
        assert!(cancelled.is_err());
    }

    fn frame_of(shade: u8) -> ScrubFrameData {
        ScrubFrameData {
            width: 1,
            height: 1,
            rgba: vec![shade; 4].into(),
        }
    }

    #[test]
    fn a_native_failure_without_ffmpeg_stays_a_per_file_failure() {
        // One undecodable MKV must not switch scrubbing off for every other video.
        let outcome = native_failure_outcome(ExtractError::Failed("mkv".into()), false);
        assert_eq!(outcome, Some(ExtractError::Failed("mkv".into())));
        let outcome = native_failure_outcome(ExtractError::Unavailable, false);
        assert!(
            matches!(outcome, Some(ExtractError::Failed(_))),
            "never the app-wide Unavailable on a platform with a native backend: {outcome:?}"
        );
        // With ffmpeg present the fallback runs; a cancel is final either way.
        assert_eq!(
            native_failure_outcome(ExtractError::Failed("x".into()), true),
            None
        );
        assert_eq!(
            native_failure_outcome(ExtractError::Cancelled, true),
            Some(ExtractError::Cancelled)
        );
        assert_eq!(
            native_failure_outcome(ExtractError::Cancelled, false),
            Some(ExtractError::Cancelled)
        );
    }

    #[test]
    fn partly_decoded_strips_are_kept_and_gaps_take_the_nearest_frame() {
        let slots = vec![None, Some(frame_of(1)), None, None, Some(frame_of(4)), None];
        let filled = fill_gaps(slots).expect("some frames decoded");
        let shades: Vec<u8> = filled.iter().map(|f| f.rgba[0]).collect();
        assert_eq!(
            shades,
            vec![1, 1, 1, 1, 4, 4],
            "previous frame, or the first decoded one for leading gaps"
        );
        assert!(
            fill_gaps(vec![None, None]).is_none(),
            "nothing decoded is a failure"
        );
        assert!(fill_gaps(Vec::new()).is_none());
        assert_eq!(
            fill_gaps(vec![Some(frame_of(7)), Some(frame_of(8))])
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn playing_keeps_waking_the_ui_until_it_stops() {
        let hub = instant_hub();
        let wakes = Arc::new(AtomicU64::new(0));
        let w = Arc::clone(&wakes);
        hub.set_waker(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(!hub.ticker_running());
        hub.set_playing(true);
        hub.set_playing(true); // idempotent: still one ticker
        // A loaded host can delay the first scheduling of the ticker. Observe two
        // actual wakes before pausing, with the same bounded wait as shutdown.
        wait_for(|| wakes.load(Ordering::SeqCst) >= 2);
        assert!(hub.ticker_running());

        hub.set_playing(false);
        wait_for(|| !hub.ticker_running());
        let stopped_at = wakes.load(Ordering::SeqCst);
        std::thread::sleep(PLAYBACK_TICK * 4);
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            stopped_at,
            "no wakes once paused"
        );

        // Playing again restarts it.
        hub.set_playing(true);
        wait_for(|| wakes.load(Ordering::SeqCst) > stopped_at);
        hub.set_playing(false);
        wait_for(|| !hub.ticker_running());
    }

    #[test]
    fn viewer_close_cancels_in_flight_viewer_job() {
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_clone = Arc::clone(&cancelled);
        let hub = ScrubHub::with_extractor(Arc::new(move |request| {
            let _ = started_tx.send(());
            while !request.cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            cancelled_clone.store(true, Ordering::SeqCst);
            Err(ExtractError::Cancelled)
        }));
        hub.viewer_open(ItemId(42), Some(Path::new("clip.mp4")), 10_000);
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        hub.viewer_close();
        wait_for(|| cancelled.load(Ordering::SeqCst));
        assert!(!hub.job_running());
    }

    #[test]
    fn unavailable_state_and_one_time_notice_fire_once_per_transition() {
        let hub = ScrubHub::with_extractor(Arc::new(|_| Err(ExtractError::Unavailable)));
        assert!(!hub.is_unavailable());
        assert!(!hub.take_unavailable_notice());

        hub.hover_enter(ItemId(1), PathBuf::from("a.mp4"), 1_000);
        wait_for(|| hub.is_unavailable());
        assert!(
            hub.take_unavailable_notice(),
            "first unavailable transition must emit a one-time notice"
        );
        assert!(
            !hub.take_unavailable_notice(),
            "notice must be consumed after the first read"
        );

        // Hovering additional videos while still unavailable must not re-fire the notice.
        hub.hover_enter(ItemId(2), PathBuf::from("b.mp4"), 1_000);
        assert!(hub.is_unavailable());
        assert!(!hub.take_unavailable_notice());
    }

    #[test]
    fn installing_decoder_mid_session_recovers_from_unavailable() {
        let available = Arc::new(AtomicBool::new(false));
        let avail_extract = Arc::clone(&available);
        let hub = ScrubHub::with_extractor(Arc::new(move |_| {
            if avail_extract.load(Ordering::Acquire) {
                Ok(strip_of(SCRUB_FRAMES, 20))
            } else {
                Err(ExtractError::Unavailable)
            }
        }));

        hub.hover_enter(ItemId(1), PathBuf::from("a.mp4"), 5_000);
        wait_for(|| hub.is_unavailable());
        assert!(hub.take_unavailable_notice());

        // Simulate installing ffmpeg while the app is running.
        available.store(true, Ordering::Release);
        hub.lock().retry_decoder_at = Some(Instant::now());
        hub.hover_enter(ItemId(2), PathBuf::from("b.mp4"), 5_000);
        wait_for(|| hub.has_strip(ItemId(2)));
        assert!(!hub.is_unavailable());
        assert!(!hub.take_unavailable_notice());
    }

    #[test]
    fn partial_strip_displays_without_poisoning_lru_cache_on_cancel() {
        let (started_tx, started_rx) = mpsc::channel::<u32>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let calls = Arc::new(AtomicU64::new(0));
        let calls_worker = Arc::clone(&calls);
        let hub = ScrubHub::with_extractor(Arc::new(move |request| {
            let n = calls_worker.fetch_add(1, Ordering::SeqCst) as u32 + 1;
            let _ = started_tx.send(n);
            if n == 1 {
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                if request.cancelled() {
                    return Err(ExtractError::Cancelled);
                }
            }
            Ok(strip_of(SCRUB_FRAMES, 50))
        }));

        let id = ItemId(88);
        hub.hover_enter(id, PathBuf::from("clip.mp4"), 10_000);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        let cancel = {
            let inner = hub.lock();
            Arc::clone(&inner.job.as_ref().unwrap().cancel)
        };
        let req = ExtractRequest {
            path: PathBuf::from("clip.mp4"),
            duration_ms: 10_000,
            cancel,
        };
        hub.update_partial_strip(id, &req, strip_of(2, 90));
        assert_eq!(hub.visible.get(), 1.0, "partial frames show immediately");
        assert_eq!(hub.display.rgba()[0], 90);
        assert!(
            !hub.has_strip(id),
            "partial strip must stay out of the LRU cache"
        );

        hub.leave(id);
        let _ = release_tx.send(());
        assert_eq!(hub.visible.get(), 0.0);
        assert!(
            !hub.has_strip(id),
            "cancelling after partial publish must not poison the LRU cache"
        );

        hub.hover_enter(id, PathBuf::from("clip.mp4"), 10_000);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);
        wait_for(|| hub.has_strip(id));
        hub.pointer(id, 200.0, 200.0);
        assert_eq!(
            hub.display.rgba()[0],
            50 + (SCRUB_FRAMES - 1) as u8,
            "re-hovering extracts the complete strip"
        );
    }
}
