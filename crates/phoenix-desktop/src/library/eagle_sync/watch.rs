//! The live background watcher on an adopted Eagle `.library`.
//!
//! The scheduling decisions live in [`Planner`], a pure state machine over (events, clock):
//! it never touches the filesystem or the database, so its tests drive it with injected events
//! and a synthetic clock. [`run_watch_loop`] is the thin thread loop around it: it polls a
//! [`LibraryWatcher`], recreates that watcher (with backoff) when it errors or the drive
//! disappears, runs the passes the planner asks for with the handle's stop flag as the cancel
//! token, and coalesces what it found into few deliveries to the UI.
//!
//! What the planner guarantees:
//! - ids that changed are synced as soon as their burst settles; an `mtime.json` or overflow
//!   (rescan) signal in the same window is *kept* and answered by a trailing full pass once the
//!   burst settled (rate limited, rescans included);
//! - an id whose `metadata.json` could not be read yet (half-written, locked) is retried with
//!   backoff, and when the retries run out a full pass picks it up;
//! - every [`WatchConfig::reconcile_interval`] a forced full pass reconciles whatever the
//!   events missed (it is cheap when nothing changed: unchanged index files are not parsed);
//! - a watcher that errors is recreated and a full pass follows, so a removed and re-attached
//!   drive catches up; [`EagleWatcherHandle::state`] reports `Recovering` meanwhile;
//! - a watcher that *stops without saying so* is caught by [`Liveness`]: the notify backends do
//!   not always error when they die (the Windows one stops on drive removal and reports no
//!   overflow), so every [`WatchConfig::probe_interval`] the loop looks at the library itself —
//!   is the root readable, did `mtime.json` / the root `metadata.json` change while no event
//!   arrived — and recreates the watcher (followed by a forced full pass) when it is deaf. The
//!   probe depends on nothing the backend does, only on the files and the event count.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use phoenix_core::FolderId;
use phoenix_watch::{LibraryWatcher, WatchEvent};

use super::{EagleSyncReport, FileSig, LiveLibrary, PassResult, is_eagle_id};

/// Timings of the watcher. The defaults are what the app runs with; tests shrink them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WatchConfig {
    /// Quiet period after the last event before a burst counts as settled.
    pub debounce: Duration,
    /// Loop tick: how often events are drained and the stop flag is checked.
    pub tick: Duration,
    /// A burst that never goes quiet is synced at the latest after this long.
    pub max_pending_age: Duration,
    /// Full passes run at most this often (rescans and `mtime.json` changes alike).
    pub full_min_interval: Duration,
    /// A forced full pass reconciles at this interval.
    pub reconcile_interval: Duration,
    /// During a burst, changes are handed to the UI at most this often.
    pub deliver_interval: Duration,
    /// First retry delay for an id that could not be read yet (doubles each attempt).
    pub retry_base: Duration,
    /// Attempts per id before a full pass is asked to pick it up instead.
    pub retry_attempts: u32,
    /// First wait before recreating a failed watcher (doubles up to `backoff_max`).
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// How often the liveness probe looks at the library itself.
    pub probe_interval: Duration,
    /// An index change nobody reported is only believed after this long without an event.
    pub probe_grace: Duration,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(800),
            tick: Duration::from_millis(100),
            max_pending_age: Duration::from_secs(3),
            full_min_interval: Duration::from_secs(5),
            reconcile_interval: Duration::from_secs(12 * 60),
            deliver_interval: Duration::from_secs(5),
            retry_base: Duration::from_millis(700),
            retry_attempts: 6,
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            probe_interval: Duration::from_secs(15),
            probe_grace: Duration::from_secs(8),
        }
    }
}

/// What a filesystem event inside the Eagle library means for the sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EagleChange {
    /// Something inside `images/<id>.info/`.
    Item(String),
    /// The root `metadata.json` (folders, tag groups).
    RootMeta,
    /// The root `mtime.json`.
    MtimeIndex,
    Ignored,
}

/// Classifies `path` by its components, so differently canonicalised event paths
/// (`/private/var`, `\\?\E:\...`) still match. `root_name` is the library folder's own name.
pub(crate) fn classify_path(path: &Path, root_name: &OsStr) -> EagleChange {
    let parts: Vec<&OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p),
            _ => None,
        })
        .collect();
    for (i, pair) in parts.windows(2).enumerate() {
        if pair[0] == "images"
            && i > 0
            && parts[i - 1] == root_name
            && let Some(id) = pair[1].to_str().and_then(|n| n.strip_suffix(".info"))
            && is_eagle_id(id)
        {
            return EagleChange::Item(id.to_string());
        }
    }
    if parts.len() >= 2 && parts[parts.len() - 2] == root_name {
        let file = parts[parts.len() - 1];
        if file == "metadata.json" {
            return EagleChange::RootMeta;
        }
        if file == "mtime.json" {
            return EagleChange::MtimeIndex;
        }
    }
    EagleChange::Ignored
}

/// Whether `path` is an item's `<id>.info` folder itself (not a file inside it).
fn is_item_dir(path: &Path, id: &str) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .and_then(|n| n.strip_suffix(".info"))
        == Some(id)
}

/// Changes accumulated since the last pass ran.
#[derive(Debug, Default)]
pub(crate) struct PendingSync {
    pub ids: BTreeSet<String>,
    pub root_meta: bool,
    pub mtime: bool,
    pub rescan: bool,
    pub since: Option<Instant>,
}

impl PendingSync {
    /// Records what `event` means; `true` when it was about the Eagle sync at all.
    pub fn absorb(&mut self, event: WatchEvent, root_name: &OsStr) -> bool {
        let path = match event {
            WatchEvent::Created(p) | WatchEvent::Modified(p) => p,
            WatchEvent::Renamed { to, .. } => to,
            // A removed `<id>.info` folder is Eagle deleting the item for good; a removed file
            // inside it is usually Eagle rewriting `metadata.json`.
            WatchEvent::Removed(p) => {
                if let EagleChange::Item(id) = classify_path(&p, root_name)
                    && is_item_dir(&p, &id)
                {
                    self.ids.insert(id);
                    self.since.get_or_insert_with(Instant::now);
                    return true;
                }
                return false;
            }
            WatchEvent::RescanRequired { .. } => {
                self.rescan = true;
                self.since.get_or_insert_with(Instant::now);
                return true;
            }
        };
        match classify_path(&path, root_name) {
            EagleChange::Item(id) => {
                self.ids.insert(id);
            }
            EagleChange::RootMeta => self.root_meta = true,
            EagleChange::MtimeIndex => self.mtime = true,
            EagleChange::Ignored => return false,
        }
        self.since.get_or_insert_with(Instant::now);
        true
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty() && !self.root_meta && !self.mtime && !self.rescan
    }
}

/// What the loop should run next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    /// Targeted sync of these ids (and the root metadata when asked).
    Ids { ids: Vec<String>, root_meta: bool },
    /// Full delta pass; `force` ignores the cached file signatures (the reconcile).
    Full { force: bool },
}

#[derive(Debug, Clone, Copy)]
struct Retry {
    attempts: u32,
    next_at: Instant,
}

/// The watcher's scheduling state machine (see the module docs).
#[derive(Debug)]
pub(crate) struct Planner {
    cfg: WatchConfig,
    root_name: std::ffi::OsString,
    pending: PendingSync,
    /// An `mtime.json` change or an overflow was seen and no full pass answered it yet.
    full_wanted: bool,
    /// The wanted full pass is the periodic reconcile (forced).
    reconcile_wanted: bool,
    retries: BTreeMap<String, Retry>,
    last_event: Option<Instant>,
    last_full: Option<Instant>,
    last_reconcile: Instant,
    /// Events that were about the Eagle sync, ever (the liveness probe compares counts).
    relevant_events: u64,
}

impl Planner {
    pub fn new(cfg: WatchConfig, root_name: &OsStr, now: Instant) -> Self {
        Self {
            cfg,
            root_name: root_name.to_os_string(),
            pending: PendingSync::default(),
            full_wanted: false,
            reconcile_wanted: false,
            retries: BTreeMap::new(),
            last_event: None,
            last_full: None,
            last_reconcile: now,
            relevant_events: 0,
        }
    }

    pub fn absorb(&mut self, event: WatchEvent, now: Instant) {
        if !self.pending.absorb(event, &self.root_name) {
            return;
        }
        self.relevant_events += 1;
        if self.pending.mtime || self.pending.rescan {
            self.full_wanted = true;
            // An overflow lost events of every kind, folder metadata included, and the index
            // may be unchanged: the pass must re-read everything, not trust the signatures.
            self.reconcile_wanted |= self.pending.rescan;
            self.pending.mtime = false;
            self.pending.rescan = false;
        }
        self.last_event = Some(now);
    }

    /// Events about the Eagle sync seen so far.
    pub fn relevant_events(&self) -> u64 {
        self.relevant_events
    }

    /// A watcher was (re)created after a gap: events may have been missed. The full pass is
    /// forced (it re-reads the root metadata and re-checks absent items), because the index
    /// files may well look unchanged to a signature check.
    pub fn force_rescan(&mut self, now: Instant) {
        self.full_wanted = true;
        self.reconcile_wanted = true;
        self.last_event = Some(now);
    }

    fn settled(&self, now: Instant) -> bool {
        self.last_event
            .is_none_or(|t| now.saturating_duration_since(t) >= self.cfg.debounce)
            || self
                .pending
                .since
                .is_some_and(|s| now.saturating_duration_since(s) >= self.cfg.max_pending_age)
    }

    /// Nothing is pending, wanted or being retried.
    pub fn is_idle(&self, now: Instant) -> bool {
        self.pending.ids.is_empty()
            && !self.pending.root_meta
            && !self.full_wanted
            && self.retries.is_empty()
            && self.settled(now)
    }

    /// The next pass to run at `now`, if any (and marks it started).
    pub fn next_action(&mut self, now: Instant) -> Option<Action> {
        if now.saturating_duration_since(self.last_reconcile) >= self.cfg.reconcile_interval {
            self.last_reconcile = now;
            self.full_wanted = true;
            self.reconcile_wanted = true;
        }
        let settled = self.settled(now);
        let mut ids: BTreeSet<String> = self
            .retries
            .iter()
            .filter(|(_, r)| r.next_at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        let mut root_meta = false;
        if settled {
            ids.append(&mut std::mem::take(&mut self.pending.ids));
            root_meta = std::mem::take(&mut self.pending.root_meta);
            self.pending.since = None;
        }
        if !ids.is_empty() || root_meta {
            return Some(Action::Ids {
                ids: ids.into_iter().collect(),
                root_meta,
            });
        }
        let full_allowed = self
            .last_full
            .is_none_or(|t| now.saturating_duration_since(t) >= self.cfg.full_min_interval);
        if self.full_wanted && settled && full_allowed {
            self.full_wanted = false;
            self.last_full = Some(now);
            let force = std::mem::take(&mut self.reconcile_wanted);
            return Some(Action::Full { force });
        }
        None
    }

    /// A targeted pass over `attempted` finished; `retry` are the ids it could not read yet
    /// (all of them when the pass failed).
    pub fn ids_done(&mut self, attempted: &[String], retry: &[String], now: Instant) {
        for id in attempted {
            if !retry.contains(id) {
                self.retries.remove(id);
            }
        }
        for id in retry {
            self.schedule_retry(id, now);
        }
    }

    /// A full pass finished; `retry` are the ids it could not ingest yet.
    pub fn full_done(&mut self, retry: &[String], now: Instant) {
        for id in retry {
            self.schedule_retry(id, now);
        }
    }

    /// A full pass failed: ask for another one later.
    pub fn full_failed(&mut self) {
        self.full_wanted = true;
    }

    fn schedule_retry(&mut self, id: &str, now: Instant) {
        let attempts = self.retries.get(id).map_or(0, |r| r.attempts) + 1;
        if attempts > self.cfg.retry_attempts {
            // Out of retries: the next full pass re-derives it from the index.
            self.retries.remove(id);
            self.full_wanted = true;
            return;
        }
        let shift = (attempts - 1).min(10);
        let delay = self.cfg.retry_base.saturating_mul(1u32 << shift);
        self.retries.insert(
            id.to_string(),
            Retry {
                attempts,
                next_at: now + delay,
            },
        );
    }

    #[cfg(test)]
    pub fn retrying(&self) -> Vec<String> {
        self.retries.keys().cloned().collect()
    }

    #[cfg(test)]
    pub fn full_is_wanted(&self) -> bool {
        self.full_wanted
    }
}

// ── Liveness ────────────────────────────────────────────────────────────────────────────

/// What one liveness probe saw: only facts about the library, nothing the notify backend says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeSample {
    /// The library root can be listed right now.
    pub root_readable: bool,
    /// Signature of the root `mtime.json` (`None` when absent).
    pub mtime: Option<FileSig>,
    /// Signature of the root `metadata.json` (`None` when absent).
    pub metadata: Option<FileSig>,
}

impl ProbeSample {
    /// Two `stat`s and one directory open: cheap enough to run every few seconds.
    pub(crate) fn take(root: &Path) -> Self {
        Self {
            root_readable: std::fs::read_dir(root).is_ok(),
            mtime: FileSig::of(&root.join("mtime.json")),
            metadata: FileSig::of(&root.join("metadata.json")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    Alive,
    /// The watcher cannot be trusted any more (the reason is logged).
    Deaf(&'static str),
}

/// Catches a watcher that died *silently* — the case the error path of `poll_events` cannot
/// see. It is a pure state machine over (clock, sample, event count), so it is tested with
/// injected samples and no backend at all.
///
/// A change of the index files that no event announced is only believed when it stays
/// unannounced for [`WatchConfig::probe_grace`] (an event may simply lag the probe), and an
/// unreadable library root is reported at once.
#[derive(Debug)]
pub(crate) struct Liveness {
    interval: Duration,
    grace: Duration,
    next_probe: Instant,
    last: Option<ProbeSample>,
    /// Event count at the previous probe.
    events_at_probe: u64,
    /// An unannounced change was seen at this time, with the event count then.
    suspect: Option<(Instant, u64)>,
}

impl Liveness {
    pub(crate) fn new(cfg: &WatchConfig, now: Instant) -> Self {
        Self {
            interval: cfg.probe_interval,
            grace: cfg.probe_grace,
            next_probe: now + cfg.probe_interval,
            last: None,
            events_at_probe: 0,
            suspect: None,
        }
    }

    pub(crate) fn due(&self, now: Instant) -> bool {
        now >= self.next_probe
    }

    /// A fresh watcher was just created: forget what the old one was judged on. `baseline` is
    /// what the library looked like at that moment, so a change between the creation and the
    /// first probe already counts.
    pub(crate) fn restart(&mut self, now: Instant, events_total: u64, baseline: ProbeSample) {
        self.next_probe = now + self.interval;
        self.last = Some(baseline);
        self.suspect = None;
        self.events_at_probe = events_total;
    }

    pub(crate) fn check(
        &mut self,
        now: Instant,
        sample: ProbeSample,
        events_total: u64,
    ) -> Verdict {
        self.next_probe = now + self.interval;
        if !sample.root_readable {
            self.last = None;
            self.suspect = None;
            return Verdict::Deaf("the library root cannot be read");
        }
        let previous = self.last.replace(sample);
        let seen_since_probe = events_total != self.events_at_probe;
        self.events_at_probe = events_total;
        if let Some((since, at)) = self.suspect {
            if events_total != at {
                // The events were only late.
                self.suspect = None;
                return Verdict::Alive;
            }
            if now.saturating_duration_since(since) >= self.grace {
                self.suspect = None;
                return Verdict::Deaf("the index changed and the watcher reported nothing");
            }
            self.next_probe = since + self.grace;
            return Verdict::Alive;
        }
        if let Some(previous) = previous {
            let changed = (sample.mtime.is_some() && sample.mtime != previous.mtime)
                || (sample.metadata.is_some() && sample.metadata != previous.metadata);
            if changed && !seen_since_probe {
                self.suspect = Some((now, events_total));
                self.next_probe = now + self.grace;
            }
        }
        Verdict::Alive
    }
}

/// How long to wait before recreating a watcher the liveness probe called deaf. A backend that
/// never delivers events at all (some network shares) would otherwise be judged deaf again every
/// probe period, and each round costs a forced full pass: the wait doubles with every verdict
/// that saw no event since the previous one, up to [`WatchConfig::backoff_max`], and starts over
/// as soon as one event arrives.
#[derive(Debug, Default)]
pub(crate) struct DeafBackoff {
    streak: u32,
    events_at: Option<u64>,
}

impl DeafBackoff {
    pub(crate) fn on_deaf(&mut self, cfg: &WatchConfig, events_total: u64) -> Duration {
        if self.events_at == Some(events_total) {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 0;
        }
        self.events_at = Some(events_total);
        cfg.backoff_initial
            .saturating_mul(1u32 << self.streak.min(10))
            .min(cfg.backoff_max)
    }
}

// ── The handle ──────────────────────────────────────────────────────────────────────────

/// What the watcher thread is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatcherState {
    /// The thread is registering the watch (a recursive watch over a huge tree takes a while).
    Starting,
    /// Events are flowing.
    Watching,
    /// The watcher failed or the library is unreachable (drive removed, asleep, remounting);
    /// the thread keeps trying to recreate it and catches up when it succeeds.
    Recovering,
    /// The thread has ended.
    Stopped,
}

impl WatcherState {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Starting,
            1 => Self::Watching,
            2 => Self::Recovering,
            _ => Self::Stopped,
        }
    }
}

/// Signals the watcher thread to stop when dropped. It never waits: the thread notices the flag
/// at its next tick (any pass it is running checks the same flag between chunks and writes
/// nothing further) and exits on its own.
pub struct EagleWatcherHandle {
    stop: Arc<AtomicBool>,
    state: Arc<AtomicU8>,
    thread: Option<JoinHandle<()>>,
}

impl EagleWatcherHandle {
    /// `true` while the thread is alive *and* the watch is actually registered: a watcher that
    /// lost its drive reports `false` until it recovers.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
            && self.state() == WatcherState::Watching
    }

    pub fn state(&self) -> WatcherState {
        if self.thread.as_ref().is_none_or(JoinHandle::is_finished) {
            return WatcherState::Stopped;
        }
        WatcherState::from_u8(self.state.load(Ordering::Acquire))
    }

    /// Asks the thread to stop without dropping the handle (the same as dropping it).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Drop for EagleWatcherHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Detach: joining here would block the UI thread behind a pass that is mid-chunk.
        drop(self.thread.take());
    }
}

/// What the watcher hands the UI: the changes since the last delivery, coalesced.
#[derive(Debug, Clone, Default)]
pub struct EagleDelivery {
    /// Changes since the previous delivery.
    pub report: EagleSyncReport,
    /// Fresh direct item counts of the folders that changed (`None`: too many, reload the tree).
    pub folder_counts: Option<Vec<(FolderId, u32)>>,
    /// Set on the delivery that ends a burst: the burst's total, for one summary toast.
    pub announce: Option<EagleSyncReport>,
}

type WatcherFactory = Box<dyn FnMut() -> Result<Box<dyn LibraryWatcher>, String> + Send>;

/// Watches the adopted Eagle library and syncs changes into `lib` as they settle, handing
/// coalesced [`EagleDelivery`]s to `on_delivery`. `None` only when `lib` has no recorded library
/// root. Never touches the disk on the calling thread: reachability is checked, and the
/// recursive watch registered, on the watcher's own thread (the handle reports `Starting` /
/// `Recovering` until the library answers).
pub fn start_eagle_watcher(
    lib: Arc<LiveLibrary>,
    on_delivery: Arc<dyn Fn(EagleDelivery) + Send + Sync>,
) -> Option<EagleWatcherHandle> {
    let root = lib.library_root.clone()?;
    let factory_root = root.clone();
    let factory: WatcherFactory = Box::new(move || {
        if !factory_root.is_dir() {
            return Err(format!("{} is not reachable", factory_root.display()));
        }
        phoenix_watch::create_watcher(factory_root.clone()).map_err(|e| e.to_string())
    });
    start_watcher_with(lib, root, on_delivery, WatchConfig::default(), factory)
}

pub(crate) fn start_watcher_with(
    lib: Arc<LiveLibrary>,
    root: PathBuf,
    on_delivery: Arc<dyn Fn(EagleDelivery) + Send + Sync>,
    cfg: WatchConfig,
    factory: WatcherFactory,
) -> Option<EagleWatcherHandle> {
    let root_name = root.file_name()?.to_os_string();
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(AtomicU8::new(0));
    let (stop_flag, state_flag) = (Arc::clone(&stop), Arc::clone(&state));
    let thread = std::thread::Builder::new()
        .name("suzaku-eagle-watch".into())
        .spawn(move || {
            run_watch_loop(
                &lib,
                &root,
                &root_name,
                &stop_flag,
                &state_flag,
                cfg,
                factory,
                on_delivery.as_ref(),
            );
            state_flag.store(3, Ordering::Release);
        })
        .ok()?;
    Some(EagleWatcherHandle {
        stop,
        state,
        thread: Some(thread),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_watch_loop(
    lib: &LiveLibrary,
    root: &Path,
    root_name: &OsStr,
    stop: &AtomicBool,
    state: &AtomicU8,
    cfg: WatchConfig,
    mut make_watcher: WatcherFactory,
    on_delivery: &(dyn Fn(EagleDelivery) + Send + Sync),
) {
    let mut planner = Planner::new(cfg, root_name, Instant::now());
    let mut liveness = Liveness::new(&cfg, Instant::now());
    let mut deaf_backoff = DeafBackoff::default();
    let mut source: Option<Box<dyn LibraryWatcher>> = None;
    let mut backoff = cfg.backoff_initial;
    let mut next_attempt = Instant::now();
    let mut had_gap = false;
    let mut last_error = String::new();
    let mut unsent = EagleSyncReport::default();
    let mut burst = EagleSyncReport::default();
    let mut last_delivery: Option<Instant> = None;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();

        if source.is_none() && now >= next_attempt {
            match make_watcher() {
                Ok(w) => {
                    source = Some(w);
                    backoff = cfg.backoff_initial;
                    state.store(1, Ordering::Release);
                    liveness.restart(
                        Instant::now(),
                        planner.relevant_events(),
                        ProbeSample::take(root),
                    );
                    if had_gap {
                        // Whatever happened while the watch was down: re-derive it from disk.
                        planner.force_rescan(Instant::now());
                    }
                }
                Err(e) => {
                    had_gap = true;
                    state.store(2, Ordering::Release);
                    if e != last_error {
                        eprintln!("suzaku: Eagle watcher unavailable: {e} (retrying)");
                        last_error = e;
                    }
                    next_attempt = Instant::now() + backoff;
                    backoff = (backoff * 2).min(cfg.backoff_max);
                }
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }

        if let Some(src) = source.as_mut() {
            match src.poll_events() {
                Ok(events) => {
                    let at = Instant::now();
                    for event in events {
                        planner.absorb(event, at);
                    }
                }
                Err(e) => {
                    // A removed drive, a dead backend: drop it and rebuild with backoff.
                    eprintln!("suzaku: Eagle watcher failed: {e}");
                    source = None;
                    had_gap = true;
                    state.store(2, Ordering::Release);
                    next_attempt = Instant::now() + backoff;
                    backoff = (backoff * 2).min(cfg.backoff_max);
                }
            }
        }

        // A watcher that died without an error: judged on the library, not on the backend.
        if source.is_some() && liveness.due(Instant::now()) {
            let sample = ProbeSample::take(root);
            if let Verdict::Deaf(why) =
                liveness.check(Instant::now(), sample, planner.relevant_events())
            {
                eprintln!("suzaku: Eagle watcher went quiet ({why}); recreating it");
                source = None;
                had_gap = true;
                state.store(2, Ordering::Release);
                next_attempt =
                    Instant::now() + deaf_backoff.on_deaf(&cfg, planner.relevant_events());
                backoff = cfg.backoff_initial;
            }
        }

        let now = Instant::now();
        if source.is_some()
            && let Some(action) = planner.next_action(now)
        {
            let started = Instant::now();
            match action {
                Action::Ids { ids, root_meta } => {
                    match lib.sync_eagle_ids_pass(&ids, root_meta, stop) {
                        Ok(result) => {
                            planner.ids_done(&ids, &result.retry, started);
                            record(&result, &mut unsent, &mut burst);
                        }
                        Err(e) => {
                            report_error(&e, &mut last_error);
                            planner.ids_done(&ids, &ids, started);
                        }
                    }
                }
                Action::Full { force } => match lib.sync_from_eagle_pass(stop, force) {
                    Ok(result) => {
                        planner.full_done(&result.retry, started);
                        record(&result, &mut unsent, &mut burst);
                    }
                    Err(e) => {
                        report_error(&e, &mut last_error);
                        planner.full_failed();
                    }
                },
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }

        // Rebuild the catalog once per burst (or at the rebuild interval), then hand the
        // coalesced changes to the UI.
        let now = Instant::now();
        let idle = planner.is_idle(now);
        lib.flush_catalog(idle, stop);
        let due =
            last_delivery.is_none_or(|t| now.saturating_duration_since(t) >= cfg.deliver_interval);
        // The burst's summary goes out when the burst ends, even if the last pass found
        // nothing new (the trailing full pass after an `mtime.json` change usually doesn't).
        let announce_now = idle && burst.has_changes();
        if (unsent.has_changes() && (idle || due)) || announce_now {
            let counts = lib.take_eagle_folder_counts();
            let announce = announce_now.then(|| std::mem::take(&mut burst));
            on_delivery(EagleDelivery {
                report: std::mem::take(&mut unsent),
                folder_counts: counts,
                announce,
            });
            last_delivery = Some(now);
        }

        std::thread::sleep(cfg.tick);
    }
}

fn record(result: &PassResult, unsent: &mut EagleSyncReport, burst: &mut EagleSyncReport) {
    if result.report.cancelled {
        return;
    }
    unsent.absorb(result.report);
    burst.absorb(result.report);
}

fn report_error(e: &str, last: &mut String) {
    if e != last {
        eprintln!("suzaku: Eagle sync failed: {e}");
        *last = e.to_string();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Receiver, Sender, channel};

    use serde_json::json;

    use super::super::test_support::*;
    use super::super::{item_id_for, now_ms};
    use super::*;

    const ROOT: &str = "Eagle.library";

    fn name() -> &'static OsStr {
        OsStr::new(ROOT)
    }

    fn item_event(id: &str) -> WatchEvent {
        WatchEvent::Modified(format!("/x/{ROOT}/images/{id}.info/metadata.json").into())
    }

    fn mtime_event() -> WatchEvent {
        WatchEvent::Modified(format!("/x/{ROOT}/mtime.json").into())
    }

    fn rescan_event() -> WatchEvent {
        WatchEvent::RescanRequired {
            reason: "overflow".into(),
        }
    }

    fn ms(base: Instant, n: u64) -> Instant {
        base + Duration::from_millis(n)
    }

    // ── Paths ───────────────────────────────────────────────────────────────────────────

    #[test]
    fn watch_paths_are_classified_by_components() {
        let n = name();
        assert_eq!(
            classify_path(
                Path::new("/x/Eagle.library/images/ABC123.info/metadata.json"),
                n
            ),
            EagleChange::Item("ABC123".into())
        );
        assert_eq!(
            classify_path(Path::new("/x/Eagle.library/images/ABC123.info/pic.jpg"), n),
            EagleChange::Item("ABC123".into())
        );
        assert_eq!(
            classify_path(Path::new("/x/Eagle.library/images/ABC123.info"), n),
            EagleChange::Item("ABC123".into())
        );
        assert_eq!(
            classify_path(Path::new("/private/x/Eagle.library/metadata.json"), n),
            EagleChange::RootMeta
        );
        assert_eq!(
            classify_path(Path::new("/x/Eagle.library/mtime.json"), n),
            EagleChange::MtimeIndex
        );
        for ignored in [
            "/x/Eagle.library/backup/backup-1.json",
            "/x/Eagle.library/images/.stage-ABC/metadata.json",
            "/x/Eagle.library/tags.json",
            "/x/Other/images/ABC123.info/metadata.json",
        ] {
            assert_eq!(
                classify_path(Path::new(ignored), n),
                EagleChange::Ignored,
                "{ignored}"
            );
        }
    }

    #[test]
    fn pending_changes_collect_items_removed_folders_and_flags() {
        let n = name();
        let mut pending = PendingSync::default();
        assert!(!pending.absorb(
            WatchEvent::Removed("/x/Eagle.library/images/GONE1.info/metadata.json".into()),
            n
        ));
        assert!(
            pending.is_empty(),
            "a removed file inside the folder is Eagle rewriting it"
        );
        assert!(pending.absorb(
            WatchEvent::Removed("/x/Eagle.library/images/GONE1.info".into()),
            n
        ));
        assert!(pending.absorb(item_event("NEW01"), n));
        assert!(pending.absorb(mtime_event(), n));
        assert!(!pending.absorb(WatchEvent::Modified("/x/Eagle.library/tags.json".into()), n));
        assert_eq!(
            pending.ids.iter().collect::<Vec<_>>(),
            vec!["GONE1", "NEW01"]
        );
        assert!(pending.mtime);
    }

    // ── Planner ─────────────────────────────────────────────────────────────────────────

    fn planner(base: Instant) -> Planner {
        Planner::new(WatchConfig::default(), name(), base)
    }

    #[test]
    fn ids_and_an_index_change_in_one_window_sync_the_ids_then_a_trailing_full_pass() {
        let t0 = Instant::now();
        let mut p = planner(t0);
        p.absorb(item_event("AAA"), ms(t0, 0));
        p.absorb(item_event("BBB"), ms(t0, 100));
        p.absorb(mtime_event(), ms(t0, 150));
        assert_eq!(
            p.next_action(ms(t0, 400)),
            None,
            "the burst has not settled"
        );
        assert_eq!(
            p.next_action(ms(t0, 1_000)),
            Some(Action::Ids {
                ids: vec!["AAA".into(), "BBB".into()],
                root_meta: false
            })
        );
        assert!(p.full_is_wanted(), "the index change was kept, not dropped");
        assert_eq!(
            p.next_action(ms(t0, 1_000)),
            Some(Action::Full { force: false })
        );
        assert!(!p.full_is_wanted());
        assert_eq!(p.next_action(ms(t0, 1_100)), None);
    }

    #[test]
    fn rescans_are_rate_limited_like_every_other_full_pass() {
        let t0 = Instant::now();
        let mut p = planner(t0);
        p.absorb(rescan_event(), ms(t0, 0));
        assert_eq!(
            p.next_action(ms(t0, 1_000)),
            Some(Action::Full { force: true }),
            "an overflow lost events of every kind: the pass re-reads everything"
        );
        p.absorb(rescan_event(), ms(t0, 1_100));
        assert_eq!(
            p.next_action(ms(t0, 2_500)),
            None,
            "inside the minimum interval"
        );
        assert!(p.full_is_wanted(), "…but not forgotten");
        assert_eq!(
            p.next_action(ms(t0, 6_200)),
            Some(Action::Full { force: true })
        );
    }

    #[test]
    fn a_burst_that_never_goes_quiet_is_still_synced() {
        let t0 = Instant::now();
        let mut p = planner(t0);
        for i in 0..8u64 {
            p.absorb(item_event(&format!("ID{i}")), ms(t0, i * 500));
        }
        // Events keep arriving every 500 ms (never 800 ms of quiet), but after 3 s it runs.
        assert_eq!(p.next_action(ms(t0, 2_000)), None);
        let action = p.next_action(ms(t0, 3_200));
        let Some(Action::Ids { ids, .. }) = action else {
            panic!("expected a targeted pass: {action:?}");
        };
        assert!(ids.len() >= 6);
    }

    #[test]
    fn unreadable_ids_are_retried_with_backoff_then_handed_to_a_full_pass() {
        let t0 = Instant::now();
        let mut p = planner(t0);
        p.absorb(item_event("TORN"), ms(t0, 0));
        let mut now = ms(t0, 1_000);
        let ids = vec!["TORN".to_string()];
        assert!(matches!(p.next_action(now), Some(Action::Ids { .. })));
        let mut attempts = 0;
        loop {
            p.ids_done(&ids, &ids, now);
            attempts += 1;
            if p.retrying().is_empty() {
                break;
            }
            assert_eq!(p.next_action(now), None, "not before its backoff");
            now += Duration::from_secs(30);
            match p.next_action(now) {
                Some(Action::Ids {
                    ids: again,
                    root_meta,
                }) => {
                    assert_eq!(again, ids);
                    assert!(!root_meta);
                }
                other => panic!("expected a retry: {other:?}"),
            }
            assert!(attempts < 20, "retries must run out");
        }
        assert_eq!(attempts, 7, "six retries, then the full pass takes over");
        assert!(p.full_is_wanted());
        // A read that works clears the retry.
        let mut q = planner(t0);
        q.ids_done(&ids, &ids, t0);
        assert_eq!(q.retrying(), ids);
        q.ids_done(&ids, &[], ms(t0, 5_000));
        assert!(q.retrying().is_empty());
    }

    #[test]
    fn a_forced_full_pass_reconciles_periodically() {
        let t0 = Instant::now();
        let mut p = planner(t0);
        assert_eq!(
            p.next_action(ms(t0, 60_000)),
            None,
            "nothing to reconcile yet"
        );
        let interval = WatchConfig::default().reconcile_interval;
        assert_eq!(
            p.next_action(t0 + interval + Duration::from_secs(1)),
            Some(Action::Full { force: true })
        );
        p.absorb(mtime_event(), t0 + interval + Duration::from_secs(10));
        assert_eq!(
            p.next_action(t0 + interval + Duration::from_secs(20)),
            Some(Action::Full { force: false }),
            "event-driven passes are not forced"
        );
    }

    #[test]
    fn the_planner_is_idle_only_when_nothing_is_pending_or_retrying() {
        let t0 = Instant::now();
        let mut p = planner(t0);
        assert!(p.is_idle(t0));
        p.absorb(item_event("AAA"), t0);
        assert!(!p.is_idle(ms(t0, 100)));
        let _ = p.next_action(ms(t0, 1_000));
        assert!(p.is_idle(ms(t0, 1_000)));
        p.ids_done(&["AAA".into()], &["AAA".into()], ms(t0, 1_000));
        assert!(!p.is_idle(ms(t0, 1_100)), "a retry is outstanding");
    }

    // ── The loop, with injected events ─────────────────────────────────────────────────

    fn item_ev(root: &Path, id: &str) -> WatchEvent {
        WatchEvent::Modified(
            root.join("images")
                .join(format!("{id}.info"))
                .join("metadata.json"),
        )
    }

    fn mtime_ev(root: &Path) -> WatchEvent {
        WatchEvent::Modified(root.join("mtime.json"))
    }

    type EventSender = Sender<Result<Vec<WatchEvent>, String>>;

    struct Scripted {
        rx: Receiver<Result<Vec<WatchEvent>, String>>,
    }

    impl LibraryWatcher for Scripted {
        fn poll_events(&mut self) -> phoenix_core::Result<Vec<WatchEvent>> {
            match self.rx.try_recv() {
                Ok(Ok(events)) => Ok(events),
                Ok(Err(e)) => Err(phoenix_core::PhoenixError::Protocol(e)),
                Err(_) => Ok(Vec::new()),
            }
        }
    }

    fn fast_cfg() -> WatchConfig {
        WatchConfig {
            debounce: Duration::from_millis(20),
            tick: Duration::from_millis(5),
            max_pending_age: Duration::from_millis(300),
            full_min_interval: Duration::from_millis(60),
            reconcile_interval: Duration::from_secs(3_600),
            deliver_interval: Duration::from_millis(40),
            retry_base: Duration::from_millis(40),
            retry_attempts: 8,
            backoff_initial: Duration::from_millis(20),
            backoff_max: Duration::from_millis(80),
            // Generous against a loaded test machine: an event that lags a probe by less than
            // the grace never condemns the watcher.
            probe_interval: Duration::from_millis(100),
            probe_grace: Duration::from_millis(700),
        }
    }

    struct Harness {
        handle: Option<EagleWatcherHandle>,
        lib: Arc<LiveLibrary>,
        tx: Arc<Mutex<Option<EventSender>>>,
        creations: Arc<AtomicUsize>,
        failures_left: Arc<AtomicUsize>,
        allow_create: Arc<AtomicBool>,
        deliveries: Arc<Mutex<Vec<EagleDelivery>>>,
    }

    impl Harness {
        fn start(f: &Fixture, failures: usize, allow_create: bool) -> Self {
            Self::start_with(f, failures, allow_create, fast_cfg())
        }

        fn start_with(f: &Fixture, failures: usize, allow_create: bool, cfg: WatchConfig) -> Self {
            let lib = Arc::new(LiveLibrary::open(&f.lib.db_path).unwrap());
            let tx = Arc::new(Mutex::new(None));
            let creations = Arc::new(AtomicUsize::new(0));
            let failures_left = Arc::new(AtomicUsize::new(failures));
            let allow = Arc::new(AtomicBool::new(allow_create));
            let deliveries = Arc::new(Mutex::new(Vec::new()));
            let (factory_tx, factory_creations, factory_failures, factory_allow) = (
                Arc::clone(&tx),
                Arc::clone(&creations),
                Arc::clone(&failures_left),
                Arc::clone(&allow),
            );
            let factory: WatcherFactory = Box::new(move || {
                if !factory_allow.load(Ordering::SeqCst) {
                    return Err("drive is away".into());
                }
                if factory_failures
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    return Err("drive is away".into());
                }
                let (sender, rx) = channel();
                *factory_tx.lock().unwrap() = Some(sender);
                factory_creations.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(Scripted { rx }) as Box<dyn LibraryWatcher>)
            });
            let sink = Arc::clone(&deliveries);
            let handle = start_watcher_with(
                Arc::clone(&lib),
                f.root.clone(),
                Arc::new(move |d| sink.lock().unwrap().push(d)),
                cfg,
                factory,
            )
            .expect("watcher thread");
            Self {
                handle: Some(handle),
                lib,
                tx,
                creations,
                failures_left,
                allow_create: allow,
                deliveries,
            }
        }

        /// Sends `events` through the current watcher. A machine so loaded that this thread
        /// stalled past the probe's grace between writing the files and sending lets the
        /// liveness probe (correctly) recreate the watcher: the old channel is closed then, and
        /// the events go through the new one (its rescan would find the files anyway).
        fn send(&self, events: Vec<WatchEvent>) {
            let mut events = events;
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let result = self
                    .tx
                    .lock()
                    .unwrap()
                    .as_ref()
                    .expect("a watcher exists")
                    .send(Ok(events));
                match result {
                    Ok(()) => return,
                    Err(returned) => {
                        events = returned.0.expect("the events come back");
                        assert!(Instant::now() < deadline, "no live watcher took the events");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }

        fn fail_current_watcher(&self) {
            self.tx
                .lock()
                .unwrap()
                .as_ref()
                .expect("a watcher exists")
                .send(Err("drive vanished".into()))
                .unwrap();
        }

        fn state(&self) -> WatcherState {
            self.handle.as_ref().unwrap().state()
        }

        fn added(&self) -> usize {
            self.deliveries
                .lock()
                .unwrap()
                .iter()
                .map(|d| d.report.added)
                .sum()
        }
    }

    /// Polls `cond` until it holds (generous timeout: the tests never depend on tight timing).
    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for: {what}");
    }

    fn has_item(lib: &LiveLibrary, eagle: &str) -> bool {
        let db = lib.db.lock().unwrap();
        item_id_for(db.conn(), eagle).unwrap().is_some()
    }

    #[test]
    fn a_new_item_event_is_ingested_and_delivered_with_one_burst_summary() {
        let f = fixture("loop-e2e");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        write_item(&f.root, "ITEMWATCHED01", "watched", 9_000, &["F1"], &[]);
        h.send(vec![item_ev(&f.root, "ITEMWATCHED01")]);
        wait_until("item ingested", || has_item(&h.lib, "ITEMWATCHED01"));
        wait_until("burst announced", || {
            h.deliveries
                .lock()
                .unwrap()
                .iter()
                .any(|d| d.announce.is_some())
        });
        let deliveries = h.deliveries.lock().unwrap();
        assert_eq!(deliveries.iter().map(|d| d.report.added).sum::<usize>(), 1);
        let announced: Vec<_> = deliveries.iter().filter_map(|d| d.announce).collect();
        assert_eq!(announced.len(), 1);
        assert_eq!(announced[0].added, 1);
        assert!(
            deliveries.iter().all(|d| d.folder_counts.is_some()),
            "few folders: fresh counts, no tree reload"
        );
    }

    #[test]
    fn a_big_burst_is_one_announcement_in_few_deliveries() {
        let f = fixture("loop-burst");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        let ids: Vec<String> = (0..400)
            .map(|i| {
                let id = format!("BURSTBURST{i:04}");
                write_item(&f.root, &id, &format!("b{i}"), 9_000, &["F1"], &[]);
                id
            })
            .collect();
        h.send(ids.iter().map(|i| item_ev(&f.root, i)).collect());
        wait_until("burst announced", || {
            h.deliveries
                .lock()
                .unwrap()
                .iter()
                .any(|d| d.announce.is_some())
        });
        assert_eq!(h.added(), 400);
        let deliveries = h.deliveries.lock().unwrap();
        assert_eq!(
            deliveries.iter().filter(|d| d.announce.is_some()).count(),
            1
        );
        assert_eq!(
            deliveries.iter().find_map(|d| d.announce).unwrap().added,
            400,
            "the announcement carries the whole burst"
        );
    }

    #[test]
    fn ids_and_an_index_change_together_still_catch_every_item() {
        let f = fixture("loop-same-window");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        // Item A has its own event; item B only shows up in the rewritten mtime.json (its events
        // were lost). Both arrive in one window.
        write_item(&f.root, "ITEMAAAAAAAAA", "a", 9_000, &["F1"], &[]);
        write_item(&f.root, "ITEMBBBBBBBBB", "b", 9_100, &["F1"], &[]);
        write_mtime(
            &f.root,
            &[
                ("ITEMAAAAAAAA1", 1_000),
                ("ITEMAAAAAAAA2", 1_100),
                ("ITEMAAAAAAAA3", 1_200),
                ("ITEMAAAAAAAAA", 9_000),
                ("ITEMBBBBBBBBB", 9_100),
            ],
        );
        h.send(vec![item_ev(&f.root, "ITEMAAAAAAAAA"), mtime_ev(&f.root)]);
        wait_until("both items", || {
            has_item(&h.lib, "ITEMAAAAAAAAA") && has_item(&h.lib, "ITEMBBBBBBBBB")
        });
        // One burst, one announcement — even though the trailing full pass added nothing new.
        wait_until("burst announced", || {
            h.deliveries
                .lock()
                .unwrap()
                .iter()
                .any(|d| d.announce.is_some())
        });
        std::thread::sleep(Duration::from_millis(200));
        let deliveries = h.deliveries.lock().unwrap();
        let announced: Vec<_> = deliveries.iter().filter_map(|d| d.announce).collect();
        assert_eq!(announced.len(), 1, "{announced:?}");
        assert_eq!(announced[0].added, 2);
    }

    #[test]
    fn an_item_event_with_its_index_update_announces_once() {
        // The usual Eagle pattern: the item's files and `mtime.json` change together, so the
        // targeted pass ingests it and the trailing full pass finds nothing left to do.
        let f = fixture("loop-announce");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        write_item(&f.root, "ITEMONCE00001", "once", 9_000, &["F1"], &[]);
        write_mtime(
            &f.root,
            &[
                ("ITEMAAAAAAAA1", 1_000),
                ("ITEMAAAAAAAA2", 1_100),
                ("ITEMAAAAAAAA3", 1_200),
                ("ITEMONCE00001", 9_000),
            ],
        );
        h.send(vec![item_ev(&f.root, "ITEMONCE00001"), mtime_ev(&f.root)]);
        wait_until("announced", || {
            h.deliveries
                .lock()
                .unwrap()
                .iter()
                .any(|d| d.announce.is_some())
        });
        std::thread::sleep(Duration::from_millis(300));
        let deliveries = h.deliveries.lock().unwrap();
        assert_eq!(
            deliveries.iter().filter(|d| d.announce.is_some()).count(),
            1
        );
        assert_eq!(deliveries.iter().map(|d| d.report.added).sum::<usize>(), 1);
    }

    #[test]
    fn a_half_written_metadata_file_is_retried_until_it_parses() {
        let f = fixture("loop-retry");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        write_item(&f.root, "ITEMHALFWRIT1", "half", 9_000, &[], &[]);
        let meta = f
            .root
            .join("images")
            .join("ITEMHALFWRIT1.info")
            .join("metadata.json");
        let good = std::fs::read(&meta).unwrap();
        std::fs::write(&meta, b"{\"id\": \"ITEMHALF").unwrap();
        h.send(vec![item_ev(&f.root, "ITEMHALFWRIT1")]);
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !has_item(&h.lib, "ITEMHALFWRIT1"),
            "torn file is not ingested"
        );
        std::fs::write(&meta, good).unwrap();
        wait_until("retry ingests it", || has_item(&h.lib, "ITEMHALFWRIT1"));
    }

    #[test]
    fn an_item_folder_removed_in_eagle_is_trashed_by_the_watcher() {
        let f = fixture("loop-removed");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        std::fs::remove_dir_all(f.root.join("images").join("ITEMAAAAAAAA3.info")).unwrap();
        h.send(vec![WatchEvent::Removed(
            f.root.join("images").join("ITEMAAAAAAAA3.info"),
        )]);
        wait_until("trashed", || trashed_at(&h.lib, "ITEMAAAAAAAA3").is_some());
    }

    #[test]
    fn a_dead_watcher_is_recreated_and_what_it_missed_is_caught_up() {
        let f = fixture("loop-recover");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        assert!(h.handle.as_ref().unwrap().is_running());
        assert_eq!(h.creations.load(Ordering::SeqCst), 1);

        // The drive goes away: the watcher errors and cannot be recreated for a while.
        h.allow_create.store(false, Ordering::SeqCst);
        h.fail_current_watcher();
        wait_until("recovering", || h.state() == WatcherState::Recovering);
        assert!(
            !h.handle.as_ref().unwrap().is_running(),
            "a dead watcher must not report itself as running"
        );

        // Eagle (on the re-attached drive) wrote an item nobody was watching for.
        write_item(&f.root, "ITEMMISSED001", "missed", 9_000, &["F1"], &[]);
        write_mtime(
            &f.root,
            &[
                ("ITEMAAAAAAAA1", 1_000),
                ("ITEMAAAAAAAA2", 1_100),
                ("ITEMAAAAAAAA3", 1_200),
                ("ITEMMISSED001", 9_000),
            ],
        );
        h.allow_create.store(true, Ordering::SeqCst);
        wait_until("watching again", || h.state() == WatcherState::Watching);
        assert_eq!(h.creations.load(Ordering::SeqCst), 2);
        wait_until("catch-up pass", || has_item(&h.lib, "ITEMMISSED001"));
        assert!(h.handle.as_ref().unwrap().is_running());
    }

    #[test]
    fn a_watcher_that_dies_without_an_error_is_recreated_by_the_liveness_probe() {
        // The Windows notify backend stops on drive removal without reporting anything and
        // never signals an overflow: `poll_events` keeps answering `Ok(empty)`. The scripted
        // watcher here does exactly that — it never errors and never sends an event.
        let f = fixture("loop-silent-death");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        assert_eq!(h.creations.load(Ordering::SeqCst), 1);
        // Eagle writes an item and its index; nothing tells the watcher.
        write_item(&f.root, "ITEMSILENT001", "silent", 9_000, &["F1"], &[]);
        write_mtime(
            &f.root,
            &[
                ("ITEMAAAAAAAA1", 1_000),
                ("ITEMAAAAAAAA2", 1_100),
                ("ITEMAAAAAAAA3", 1_200),
                ("ITEMSILENT001", 9_000),
            ],
        );
        wait_until("watcher recreated", || {
            h.creations.load(Ordering::SeqCst) >= 2
        });
        wait_until("forced catch-up pass", || has_item(&h.lib, "ITEMSILENT001"));
        wait_until("watching again", || h.state() == WatcherState::Watching);
    }

    #[test]
    fn a_healthy_quiet_watcher_is_not_recreated() {
        let f = fixture("loop-quiet");
        let h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        std::thread::sleep(Duration::from_millis(1_500));
        assert_eq!(h.creations.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn announced_changes_keep_the_watcher_alive() {
        let f = fixture("loop-announced");
        // A grace far above what a loaded machine can stall this thread for between writing the
        // files and sending their events (a stall past the grace is a real "deaf" verdict).
        let grace = Duration::from_millis(2_500);
        let h = Harness::start_with(
            &f,
            0,
            true,
            WatchConfig {
                probe_grace: grace,
                ..fast_cfg()
            },
        );
        wait_until("watching", || h.state() == WatcherState::Watching);
        write_item(&f.root, "ITEMLOUD00001", "loud", 9_000, &["F1"], &[]);
        write_mtime(
            &f.root,
            &[
                ("ITEMAAAAAAAA1", 1_000),
                ("ITEMAAAAAAAA2", 1_100),
                ("ITEMAAAAAAAA3", 1_200),
                ("ITEMLOUD00001", 9_000),
            ],
        );
        h.send(vec![item_ev(&f.root, "ITEMLOUD00001"), mtime_ev(&f.root)]);
        wait_until("synced", || has_item(&h.lib, "ITEMLOUD00001"));
        // Several probes after the announced change, and past the grace.
        std::thread::sleep(grace + Duration::from_millis(500));
        assert_eq!(
            h.creations.load(Ordering::SeqCst),
            1,
            "announced changes never recreate the watcher"
        );
    }

    #[test]
    fn an_unreachable_library_is_reported_until_it_comes_back() {
        let f = fixture("loop-unreachable");
        let h = Harness::start(&f, 3, true);
        wait_until("recovering", || h.state() == WatcherState::Recovering);
        assert!(!h.handle.as_ref().unwrap().is_running());
        wait_until("watching", || h.state() == WatcherState::Watching);
        assert_eq!(h.failures_left.load(Ordering::SeqCst), 0);
        assert!(h.handle.as_ref().unwrap().is_running());
    }

    #[test]
    fn dropping_the_handle_returns_at_once_and_the_pass_stops_writing() {
        let f = fixture("loop-drop");
        let mut h = Harness::start(&f, 0, true);
        wait_until("watching", || h.state() == WatcherState::Watching);
        let ids: Vec<String> = (0..1_500)
            .map(|i| {
                let id = format!("DROPDROPDR{i:04}");
                write_item(&f.root, &id, &format!("d{i}"), 9_000, &[], &[]);
                id
            })
            .collect();
        h.send(ids.iter().map(|i| item_ev(&f.root, i)).collect());
        wait_until("a chunk landed", || {
            super::super::test_support::item_count(&h.lib) > 3
        });
        let started = Instant::now();
        drop(h.handle.take());
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "Drop must not wait for the pass: {:?}",
            started.elapsed()
        );
        // The thread exits at its next check and releases the library…
        wait_until("thread gone", || Arc::strong_count(&h.lib) == 1);
        // …and nothing is written afterwards.
        let settled = super::super::test_support::item_count(&h.lib);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(super::super::test_support::item_count(&h.lib), settled);
    }

    #[test]
    fn a_library_without_a_recorded_root_gets_no_watcher() {
        let f = fixture("loop-bare");
        let dir = f.dir.join("bare");
        std::fs::create_dir_all(&dir).unwrap();
        let bare = Arc::new(LiveLibrary::open(&dir.join("bare.db")).unwrap());
        assert!(start_eagle_watcher(bare, Arc::new(|_| {})).is_none());
    }

    #[test]
    fn the_real_watcher_starts_without_touching_the_disk_and_stops_on_drop() {
        let f = fixture("loop-real");
        let lib = Arc::new(LiveLibrary::open(&f.lib.db_path).unwrap());
        let handle = start_eagle_watcher(Arc::clone(&lib), Arc::new(|_| {})).expect("started");
        wait_until("registered", || handle.is_running());
        // Also a real filesystem event reaches the sync (generous wait, condition based).
        write_item(&f.root, "ITEMREALFS001", "real", 9_500, &["F1"], &[]);
        write_mtime(
            &f.root,
            &[
                ("ITEMAAAAAAAA1", 1_000),
                ("ITEMAAAAAAAA2", 1_100),
                ("ITEMAAAAAAAA3", 1_200),
                ("ITEMREALFS001", 9_500),
            ],
        );
        wait_until("real event synced", || has_item(&lib, "ITEMREALFS001"));
        drop(handle);
        wait_until("thread gone", || Arc::strong_count(&lib) == 1);
        let _ = now_ms();
        let _ = json!({});
    }
}

#[cfg(test)]
mod liveness_tests {
    use super::*;

    fn sig(len: u64, secs: u64) -> Option<FileSig> {
        Some(FileSig {
            len,
            modified: std::time::UNIX_EPOCH + Duration::from_secs(secs),
        })
    }

    fn sample(mtime: Option<FileSig>) -> ProbeSample {
        ProbeSample {
            root_readable: true,
            mtime,
            metadata: sig(10, 1),
        }
    }

    fn cfg() -> WatchConfig {
        WatchConfig {
            probe_interval: Duration::from_secs(15),
            probe_grace: Duration::from_secs(8),
            ..WatchConfig::default()
        }
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn a_silently_dead_backend_is_caught_by_an_index_change_nobody_reported() {
        let t0 = Instant::now();
        let mut live = Liveness::new(&cfg(), t0);
        assert!(!live.due(at(t0, 14)));
        assert!(live.due(at(t0, 15)));
        // Baseline.
        assert_eq!(
            live.check(at(t0, 15), sample(sig(5, 100)), 0),
            Verdict::Alive
        );
        // Eagle rewrote mtime.json; the dead backend delivered no event at all.
        assert_eq!(
            live.check(at(t0, 30), sample(sig(6, 130)), 0),
            Verdict::Alive
        );
        assert!(
            !live.due(at(t0, 35)),
            "re-checked after the grace, not before"
        );
        assert!(live.due(at(t0, 38)));
        // Still nothing: now it is believed.
        assert_eq!(
            live.check(at(t0, 38), sample(sig(6, 130)), 0),
            Verdict::Deaf("the index changed and the watcher reported nothing")
        );
    }

    #[test]
    fn events_that_merely_lag_the_probe_do_not_condemn_a_healthy_watcher() {
        let t0 = Instant::now();
        let mut live = Liveness::new(&cfg(), t0);
        live.check(at(t0, 15), sample(sig(5, 100)), 0);
        // Changed, event not yet delivered at probe time...
        assert_eq!(
            live.check(at(t0, 30), sample(sig(6, 130)), 0),
            Verdict::Alive
        );
        // ...and it arrives before the grace ends.
        assert_eq!(
            live.check(at(t0, 38), sample(sig(6, 130)), 1),
            Verdict::Alive
        );
        // Later quiet probes stay quiet.
        assert_eq!(
            live.check(at(t0, 53), sample(sig(6, 130)), 1),
            Verdict::Alive
        );
        // And a change that *was* announced before the probe is never suspect.
        assert_eq!(
            live.check(at(t0, 68), sample(sig(7, 160)), 2),
            Verdict::Alive
        );
        assert_eq!(
            live.check(at(t0, 83), sample(sig(7, 160)), 2),
            Verdict::Alive
        );
    }

    #[test]
    fn an_idle_library_with_a_quiet_watcher_is_alive_forever() {
        let t0 = Instant::now();
        let mut live = Liveness::new(&cfg(), t0);
        for n in 1..40 {
            assert_eq!(
                live.check(at(t0, 15 * n), sample(sig(5, 100)), 0),
                Verdict::Alive
            );
        }
    }

    #[test]
    fn an_unreadable_root_is_reported_at_once() {
        let t0 = Instant::now();
        let mut live = Liveness::new(&cfg(), t0);
        live.check(at(t0, 15), sample(sig(5, 100)), 0);
        let gone = ProbeSample {
            root_readable: false,
            mtime: None,
            metadata: None,
        };
        assert_eq!(
            live.check(at(t0, 30), gone, 0),
            Verdict::Deaf("the library root cannot be read")
        );
    }

    #[test]
    fn a_backend_that_never_delivers_is_retried_ever_more_slowly_until_an_event_arrives() {
        let cfg = WatchConfig {
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            ..WatchConfig::default()
        };
        let mut b = DeafBackoff::default();
        let waits: Vec<u64> = (0..9).map(|_| b.on_deaf(&cfg, 7).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        // One event since the last verdict: the watcher works, start over.
        assert_eq!(b.on_deaf(&cfg, 8).as_secs(), 1);
        assert_eq!(b.on_deaf(&cfg, 8).as_secs(), 2);
    }

    #[test]
    fn a_fresh_watcher_starts_from_a_clean_baseline() {
        let t0 = Instant::now();
        let mut live = Liveness::new(&cfg(), t0);
        live.check(at(t0, 15), sample(sig(5, 100)), 0);
        live.check(at(t0, 30), sample(sig(6, 130)), 0); // suspect
        live.restart(at(t0, 31), 0, sample(sig(6, 130)));
        // The change that made the old watcher suspect is not held against the new one.
        assert_eq!(
            live.check(at(t0, 46), sample(sig(6, 130)), 0),
            Verdict::Alive
        );
        assert_eq!(
            live.check(at(t0, 61), sample(sig(6, 130)), 0),
            Verdict::Alive
        );
    }
}
