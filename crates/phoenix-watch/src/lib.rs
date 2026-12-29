//! Platform-specific filesystem watcher + debounced event queue (Windows USN journal,
//! macOS FSEvents, Linux inotify/fanotify) for watched inbox folders and reconciliation
//! (D15, D24, D27).
//!
//! Every supported platform uses [`notify::RecommendedWatcher`], which selects the native
//! backend: inotify on Linux, FSEvents on macOS, and `ReadDirectoryChangesW` on Windows.
//! Raw backend notifications are coalesced by [`DebouncedWatchQueue`] so a burst of writes to
//! one file becomes a single [`WatchEvent`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use phoenix_core::Result;
pub use phoenix_protocol::WatchEvent;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

/// Default quiet period used by [`DebouncedWatchQueue::default`] and [`create_watcher`].
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);

/// Maximum raw backend notifications drained per `poll()` tick before collapsing a burst into
/// [`WatchEvent::RescanRequired`].
const MAX_EVENTS_PER_POLL: usize = 8_192;

/// Maximum pending debounced paths retained before collapsing into [`WatchEvent::RescanRequired`].
const MAX_PENDING_PATHS: usize = 16_384;

/// Upper bound on discarded queued notifications when collapsing an overflow burst in one tick.
const MAX_OVERFLOW_DISCARD_PER_POLL: usize = 65_536;

pub trait LibraryWatcher: Send {
    fn poll_events(&mut self) -> Result<Vec<WatchEvent>>;
}

/// Create the platform watcher for `root`, watching recursively.
///
/// Backends that `phoenix-watch` does not target return
/// [`PhoenixError::Unsupported`](phoenix_core::PhoenixError::Unsupported) rather than failing
/// the build.
pub fn create_watcher(root: PathBuf) -> Result<Box<dyn LibraryWatcher>> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux::LinuxWatcher::new(root)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacOsFsEventsWatcher::new(root)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsUsnWatcher::new(root)?))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        drop(root);
        Err(phoenix_core::PhoenixError::Unsupported(
            "filesystem watching is only supported on Linux, macOS, and Windows".into(),
        ))
    }
}

/// Net effect of the events seen for one path inside the current debounce window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Created,
    Modified,
    Removed,
}

impl PendingKind {
    fn into_event(self, path: PathBuf) -> WatchEvent {
        match self {
            Self::Created => WatchEvent::Created(path),
            Self::Modified => WatchEvent::Modified(path),
            Self::Removed => WatchEvent::Removed(path),
        }
    }
}

#[derive(Debug, Clone)]
struct PendingEvent {
    kind: PendingKind,
    last_seen: Instant,
    seq: u64,
}

/// Coalesces rapid `Created` / `Modified` / `Removed` notifications per path.
///
/// An entry is released by [`DebouncedWatchQueue::drain_ready`] once no newer notification for
/// that path arrived within the configured window. Opposing events cancel out: a file created
/// and removed again inside one window produces nothing, while a removal followed by a
/// recreation becomes a single `Modified` for the path that already existed in the index.
#[derive(Debug)]
pub struct DebouncedWatchQueue {
    window: Duration,
    pending: BTreeMap<PathBuf, PendingEvent>,
    immediate: Vec<WatchEvent>,
    next_seq: u64,
}

impl Default for DebouncedWatchQueue {
    fn default() -> Self {
        Self::new(DEFAULT_DEBOUNCE)
    }
}

impl DebouncedWatchQueue {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            pending: BTreeMap::new(),
            immediate: Vec::new(),
            next_seq: 0,
        }
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    /// Queue an event stamped at the current instant.
    pub fn push(&mut self, event: WatchEvent) {
        self.push_at(event, Instant::now());
    }

    /// Queue an event that occurred at `at`; exposed so debounce behaviour is testable
    /// without sleeping.
    pub fn push_at(&mut self, event: WatchEvent, at: Instant) {
        match event {
            WatchEvent::Created(path) => self.merge(path, PendingKind::Created, at),
            WatchEvent::Modified(path) => self.merge(path, PendingKind::Modified, at),
            WatchEvent::Removed(path) => self.merge(path, PendingKind::Removed, at),
            WatchEvent::Renamed { from, to } => {
                self.merge(from, PendingKind::Removed, at);
                self.merge(to, PendingKind::Created, at);
            }
            WatchEvent::RescanRequired { .. } => {
                self.pending.clear();
                if !self
                    .immediate
                    .iter()
                    .any(|e| matches!(e, WatchEvent::RescanRequired { .. }))
                {
                    self.immediate.push(event);
                }
            }
        }
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Events whose quiet period ended at or before `now`, plus any immediate events.
    pub fn drain_ready(&mut self, now: Instant) -> Vec<WatchEvent> {
        let mut ready = std::mem::take(&mut self.immediate);
        let mut due: Vec<(u64, PathBuf)> = self
            .pending
            .iter()
            .filter(|(_, pending)| now.saturating_duration_since(pending.last_seen) >= self.window)
            .map(|(path, pending)| (pending.seq, path.clone()))
            .collect();
        due.sort_unstable();
        for (_, path) in due {
            if let Some(pending) = self.pending.remove(&path) {
                ready.push(pending.kind.into_event(path));
            }
        }
        ready
    }

    /// [`DebouncedWatchQueue::drain_ready`] evaluated at the current instant.
    pub fn drain_ready_now(&mut self) -> Vec<WatchEvent> {
        self.drain_ready(Instant::now())
    }

    pub fn len(&self) -> usize {
        self.pending.len() + self.immediate.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.immediate.is_empty()
    }

    fn merge(&mut self, path: PathBuf, kind: PendingKind, at: Instant) {
        match self.pending.get_mut(&path) {
            Some(pending) => match coalesce(pending.kind, kind) {
                Some(merged) => {
                    pending.kind = merged;
                    if at > pending.last_seen {
                        pending.last_seen = at;
                    }
                }
                None => {
                    self.pending.remove(&path);
                }
            },
            None => {
                let seq = self.next_seq;
                self.next_seq += 1;
                self.pending.insert(
                    path,
                    PendingEvent {
                        kind,
                        last_seen: at,
                        seq,
                    },
                );
            }
        }
    }
}

fn coalesce(current: PendingKind, incoming: PendingKind) -> Option<PendingKind> {
    use PendingKind::{Created, Modified, Removed};
    match (current, incoming) {
        (Created, Created | Modified) => Some(Created),
        (Created, Removed) => None,
        (Modified, Created | Modified) => Some(Modified),
        (Modified, Removed) => Some(Removed),
        (Removed, Created | Modified) => Some(Modified),
        (Removed, Removed) => Some(Removed),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
mod native {
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::time::{Duration, Instant};

    use notify::event::{ModifyKind, RenameMode};
    use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
    use phoenix_core::{PhoenixError, Result};

    use crate::{DEFAULT_DEBOUNCE, DebouncedWatchQueue, WatchEvent};

    /// `notify`-backed recursive watcher shared by the Linux, macOS, and Windows modules.
    pub(crate) struct NativeWatcher {
        _watcher: RecommendedWatcher,
        events: Receiver<notify::Result<Event>>,
        queue: DebouncedWatchQueue,
    }

    impl NativeWatcher {
        pub(crate) fn new(root: PathBuf) -> Result<Self> {
            Self::with_debounce(root, DEFAULT_DEBOUNCE)
        }

        pub(crate) fn with_debounce(root: PathBuf, window: Duration) -> Result<Self> {
            let (sender, events) = mpsc::channel();
            let mut watcher = RecommendedWatcher::new(
                move |event: notify::Result<Event>| {
                    // Drop Linux/OS access-only notifications before enqueueing so reading files
                    // or traversing unchanged directories never consumes the poll burst budget.
                    if matches!(&event, Ok(e) if e.kind.is_access() && !e.need_rescan()) {
                        return;
                    }
                    let _ = sender.send(event);
                },
                Config::default(),
            )
            .map_err(|error| {
                PhoenixError::Protocol(format!(
                    "cannot start a filesystem watcher for {}: {error}",
                    root.display()
                ))
            })?;
            watcher
                .watch(&root, RecursiveMode::Recursive)
                .map_err(|error| {
                    PhoenixError::InvalidInput(format!("cannot watch {}: {error}", root.display()))
                })?;
            Ok(Self {
                _watcher: watcher,
                events,
                queue: DebouncedWatchQueue::new(window),
            })
        }

        /// Drain backend notifications into the debounce queue and return the events whose
        /// quiet period has elapsed.
        pub(crate) fn poll(&mut self) -> Result<Vec<WatchEvent>> {
            poll_receiver(&self.events, &mut self.queue)
        }
    }

    pub(crate) fn poll_receiver(
        events: &Receiver<notify::Result<Event>>,
        queue: &mut DebouncedWatchQueue,
    ) -> Result<Vec<WatchEvent>> {
        let mut drained = 0usize;
        loop {
            if drained >= crate::MAX_EVENTS_PER_POLL
                || queue.pending_len() >= crate::MAX_PENDING_PATHS
            {
                // Drain excess burst events (bounded per tick) and collapse to a single rescan.
                for _ in 0..crate::MAX_OVERFLOW_DISCARD_PER_POLL {
                    match events.try_recv() {
                        Ok(_) => {}
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            return Err(PhoenixError::Protocol(
                                "filesystem watcher stopped unexpectedly".into(),
                            ));
                        }
                    }
                }
                queue.push(WatchEvent::RescanRequired {
                    reason: "filesystem watcher event burst exceeded poll limit; rescan required"
                        .into(),
                });
                break;
            }
            match events.try_recv() {
                Ok(Ok(event)) => {
                    if event.kind.is_access() && !event.need_rescan() {
                        continue;
                    }
                    let mapped_events = map_event(&event);
                    if mapped_events.is_empty() {
                        continue;
                    }
                    drained += 1;
                    for mapped in mapped_events {
                        // macOS FSEvents sets cumulative historical flags (e.g. ItemCreated +
                        // ItemRemoved on deletion), causing notify to emit Create then Remove
                        // in the same batch; without this guard DebouncedWatchQueue cancels
                        // (Created, Removed) to None and drops real deletions. Use
                        // `symlink_metadata` so newly created dangling symlinks are not
                        // misclassified as removed.
                        #[cfg(target_os = "macos")]
                        let mapped = match mapped {
                            WatchEvent::Created(path) | WatchEvent::Modified(path)
                                if std::fs::symlink_metadata(&path).is_err() =>
                            {
                                WatchEvent::Removed(path)
                            }
                            other => other,
                        };
                        queue.push(mapped);
                    }
                }
                Ok(Err(error)) => {
                    drained += 1;
                    queue.push(WatchEvent::RescanRequired {
                        reason: format!("filesystem watcher error: {error}"),
                    });
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return Err(PhoenixError::Protocol(
                        "filesystem watcher stopped unexpectedly".into(),
                    ));
                }
            }
        }
        Ok(queue.drain_ready(Instant::now()))
    }

    pub(crate) fn map_event(event: &Event) -> Vec<WatchEvent> {
        if event.need_rescan() {
            return vec![WatchEvent::RescanRequired {
                reason: "filesystem watcher dropped events; rescan required".into(),
            }];
        }
        if event.kind.is_access() {
            return Vec::new();
        }
        if let EventKind::Modify(ModifyKind::Name(mode)) = &event.kind {
            return map_rename(mode, &event.paths);
        }
        let build: fn(PathBuf) -> WatchEvent = if event.kind.is_create() {
            WatchEvent::Created
        } else if event.kind.is_remove() {
            WatchEvent::Removed
        } else {
            WatchEvent::Modified
        };
        event.paths.iter().cloned().map(build).collect()
    }

    fn map_rename(mode: &RenameMode, paths: &[PathBuf]) -> Vec<WatchEvent> {
        match mode {
            RenameMode::From => paths
                .first()
                .map(|path| vec![WatchEvent::Removed(path.clone())])
                .unwrap_or_default(),
            RenameMode::To => paths
                .first()
                .map(|path| vec![WatchEvent::Created(path.clone())])
                .unwrap_or_default(),
            RenameMode::Both | RenameMode::Any | RenameMode::Other => match paths {
                [from, to] => vec![
                    WatchEvent::Removed(from.clone()),
                    WatchEvent::Created(to.clone()),
                ],
                [single] => vec![WatchEvent::Modified(single.clone())],
                _ => paths.iter().cloned().map(WatchEvent::Modified).collect(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::*;

    fn path(name: &str) -> PathBuf {
        PathBuf::from(name)
    }

    #[test]
    fn coalesces_created_and_modified_into_created() {
        let mut queue = DebouncedWatchQueue::new(Duration::from_millis(200));
        let start = Instant::now();
        queue.push_at(WatchEvent::Created(path("a.jpg")), start);
        queue.push_at(
            WatchEvent::Modified(path("a.jpg")),
            start + Duration::from_millis(50),
        );
        assert!(
            queue
                .drain_ready(start + Duration::from_millis(100))
                .is_empty()
        );
        assert_eq!(
            queue.drain_ready(start + Duration::from_millis(260)),
            vec![WatchEvent::Created(path("a.jpg"))]
        );
        assert!(queue.drain_ready(start + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn created_then_removed_cancels_out() {
        let mut queue = DebouncedWatchQueue::default();
        let start = Instant::now();
        queue.push_at(WatchEvent::Created(path("temp.png")), start);
        queue.push_at(
            WatchEvent::Removed(path("temp.png")),
            start + Duration::from_millis(10),
        );
        assert!(queue.is_empty());
        assert!(queue.drain_ready(start + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn modified_then_removed_becomes_removed() {
        let mut queue = DebouncedWatchQueue::default();
        let start = Instant::now();
        queue.push_at(WatchEvent::Modified(path("old.mov")), start);
        queue.push_at(
            WatchEvent::Removed(path("old.mov")),
            start + Duration::from_millis(10),
        );
        assert_eq!(
            queue.drain_ready(start + Duration::from_secs(1)),
            vec![WatchEvent::Removed(path("old.mov"))]
        );
    }

    #[test]
    fn removed_then_recreated_becomes_modified() {
        let mut queue = DebouncedWatchQueue::default();
        let start = Instant::now();
        queue.push_at(WatchEvent::Removed(path("asset.psd")), start);
        queue.push_at(
            WatchEvent::Created(path("asset.psd")),
            start + Duration::from_millis(10),
        );
        assert_eq!(
            queue.drain_ready(start + Duration::from_secs(1)),
            vec![WatchEvent::Modified(path("asset.psd"))]
        );
    }

    #[test]
    fn repeated_modifications_release_once() {
        let mut queue = DebouncedWatchQueue::new(Duration::from_millis(100));
        let start = Instant::now();
        for step in 0..5 {
            queue.push_at(
                WatchEvent::Modified(path("big.psb")),
                start + Duration::from_millis(step * 10),
            );
        }
        assert_eq!(
            queue.drain_ready(start + Duration::from_millis(150)),
            vec![WatchEvent::Modified(path("big.psb"))]
        );
    }

    #[test]
    fn paths_debounce_independently() {
        let mut queue = DebouncedWatchQueue::new(Duration::from_millis(100));
        let start = Instant::now();
        queue.push_at(WatchEvent::Created(path("one.jpg")), start);
        queue.push_at(
            WatchEvent::Created(path("two.jpg")),
            start + Duration::from_millis(80),
        );
        assert_eq!(
            queue.drain_ready(start + Duration::from_millis(120)),
            vec![WatchEvent::Created(path("one.jpg"))]
        );
        assert_eq!(
            queue.drain_ready(start + Duration::from_millis(200)),
            vec![WatchEvent::Created(path("two.jpg"))]
        );
    }

    #[test]
    fn rename_expands_to_removed_and_created() {
        let mut queue = DebouncedWatchQueue::default();
        let start = Instant::now();
        queue.push_at(
            WatchEvent::Renamed {
                from: path("old.jpg"),
                to: path("new.jpg"),
            },
            start,
        );
        assert_eq!(
            queue.drain_ready(start + Duration::from_secs(1)),
            vec![
                WatchEvent::Removed(path("old.jpg")),
                WatchEvent::Created(path("new.jpg")),
            ]
        );
    }

    #[test]
    fn rescan_notifications_bypass_the_window_and_clear_stale_pending() {
        let mut queue = DebouncedWatchQueue::default();
        let start = Instant::now();
        queue.push_at(WatchEvent::Created(path("stale_a.jpg")), start);
        queue.push_at(WatchEvent::Modified(path("stale_b.jpg")), start);
        assert_eq!(queue.pending_len(), 2);

        queue.push_at(
            WatchEvent::RescanRequired {
                reason: "journal overflow".into(),
            },
            start,
        );
        assert_eq!(queue.pending_len(), 0);
        assert_eq!(
            queue.drain_ready(start),
            vec![WatchEvent::RescanRequired {
                reason: "journal overflow".into()
            }]
        );
        // Even after the debounce window expires, the stale entries must not reappear.
        assert!(queue.drain_ready(start + Duration::from_secs(5)).is_empty());
    }

    #[test]
    fn drain_ready_now_releases_quiet_events() {
        let mut queue = DebouncedWatchQueue::new(Duration::ZERO);
        queue.push(WatchEvent::Created(path("instant.jpg")));
        assert_eq!(
            queue.drain_ready_now(),
            vec![WatchEvent::Created(path("instant.jpg"))]
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    mod native {
        use super::*;

        #[test]
        fn rescan_flags_become_rescan_required_events() {
            let event =
                notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
            assert_eq!(
                crate::native::map_event(&event),
                vec![WatchEvent::RescanRequired {
                    reason: "filesystem watcher dropped events; rescan required".into()
                }]
            );
        }

        #[test]
        fn access_events_do_not_trigger_rescan_required_even_past_poll_cap() {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut queue = DebouncedWatchQueue::new(Duration::ZERO);
            for i in 0..(crate::MAX_EVENTS_PER_POLL + 2_000) {
                let mut ev = notify::Event::new(notify::EventKind::Access(
                    notify::event::AccessKind::Open(notify::event::AccessMode::Read),
                ));
                ev.paths.push(PathBuf::from(format!("read_{i}.png")));
                tx.send(Ok(ev)).unwrap();
            }
            let out = crate::native::poll_receiver(&rx, &mut queue).expect("poll access burst");
            assert!(
                out.is_empty(),
                "access-only events must never trigger RescanRequired: {out:?}"
            );
            assert!(queue.is_empty());
        }

        #[test]
        fn write_burst_past_poll_cap_collapses_to_rescan_required() {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut queue = DebouncedWatchQueue::new(Duration::from_secs(10));
            for i in 0..(crate::MAX_EVENTS_PER_POLL + 50) {
                let mut ev =
                    notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::File));
                ev.paths.push(PathBuf::from(format!("created_{i}.png")));
                tx.send(Ok(ev)).unwrap();
            }
            let out = crate::native::poll_receiver(&rx, &mut queue).expect("poll write burst");
            assert_eq!(out.len(), 1);
            assert!(matches!(out[0], WatchEvent::RescanRequired { .. }));
            assert_eq!(
                queue.pending_len(),
                0,
                "stale pending entries must be cleared on burst collapse"
            );
        }

        #[cfg(target_os = "linux")]
        static INOTIFY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

        #[cfg(target_os = "linux")]
        #[test]
        fn reading_many_files_on_linux_does_not_trigger_rescan_required() {
            let _guard = INOTIFY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path().to_path_buf();
            let mut files = Vec::with_capacity(64);
            for i in 0..64 {
                let p = root.join(format!("unchanged_{i}.txt"));
                std::fs::write(&p, b"data").expect("seed file");
                files.push(p);
            }
            let mut watcher = create_watcher(root).expect("create watcher");
            std::thread::sleep(Duration::from_millis(50));
            let _ = watcher.poll_events().expect("initial poll");

            // Read across the watched files > MAX_EVENTS_PER_POLL times (10,240 opens/reads).
            for _ in 0..160 {
                for p in &files {
                    let _ = std::fs::read(p).expect("read watched file");
                }
            }
            std::thread::sleep(Duration::from_millis(50));
            let events = watcher.poll_events().expect("poll after reads");
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, WatchEvent::RescanRequired { .. })),
                "reading unchanged files must not emit RescanRequired: {events:?}"
            );
        }

        #[test]
        fn create_watcher_rejects_a_missing_root() {
            let temp = tempfile::tempdir().expect("tempdir");
            let missing = temp.path().join("does-not-exist");
            assert!(create_watcher(missing).is_err());
        }

        #[test]
        fn create_watcher_detects_create_modify_and_remove() {
            #[cfg(target_os = "linux")]
            let _guard = INOTIFY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path().to_path_buf();
            let mut watcher = create_watcher(root.clone()).expect("create watcher");
            // Give the native backend a moment to register before touching the directory.
            std::thread::sleep(Duration::from_millis(150));

            let file = root.join("phoenix-watch-lifecycle.png");
            std::fs::write(&file, b"first").expect("create file");
            assert!(
                wait_for_event(
                    &mut *watcher,
                    &file,
                    Duration::from_secs(10),
                    |event| !matches!(event, WatchEvent::Removed(_))
                ),
                "no create/modify event for {}",
                file.display()
            );

            std::thread::sleep(Duration::from_millis(400));
            std::fs::write(&file, b"second write").expect("modify file");
            assert!(
                wait_for_event(
                    &mut *watcher,
                    &file,
                    Duration::from_secs(10),
                    |event| !matches!(event, WatchEvent::Removed(_))
                ),
                "no modify event for {}",
                file.display()
            );

            std::thread::sleep(Duration::from_millis(400));
            std::fs::remove_file(&file).expect("remove file");
            assert!(
                wait_for_event(
                    &mut *watcher,
                    &file,
                    Duration::from_secs(10),
                    |event| matches!(event, WatchEvent::Removed(_))
                ),
                "no remove event for {}",
                file.display()
            );
        }

        fn wait_for_event(
            watcher: &mut dyn LibraryWatcher,
            file: &Path,
            timeout: Duration,
            matches_event: fn(&WatchEvent) -> bool,
        ) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                let events = watcher.poll_events().expect("poll events");
                if events
                    .iter()
                    .any(|event| event_involves(event, file) && matches_event(event))
                {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        }

        fn event_involves(event: &WatchEvent, file: &Path) -> bool {
            match event {
                WatchEvent::Created(path)
                | WatchEvent::Modified(path)
                | WatchEvent::Removed(path) => same_file(path, file),
                WatchEvent::Renamed { from, to } => same_file(from, file) || same_file(to, file),
                WatchEvent::RescanRequired { .. } => false,
            }
        }

        /// Compare paths by canonical parent + file name so macOS `/var` -> `/private/var`
        /// rewrites and Windows verbatim prefixes do not hide a match.
        fn same_file(left: &Path, right: &Path) -> bool {
            if left == right {
                return true;
            }
            if left.file_name() != right.file_name() {
                return false;
            }
            match (
                left.parent().and_then(|parent| parent.canonicalize().ok()),
                right.parent().and_then(|parent| parent.canonicalize().ok()),
            ) {
                (Some(left), Some(right)) => left == right,
                _ => false,
            }
        }
    }
}
