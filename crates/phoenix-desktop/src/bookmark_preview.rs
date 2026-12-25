//! Privacy-safe `.url` web bookmark preview resolution, caching, and browser launch.
//!
//! Never reads or displays `.url` contents for items inside locked folders (or while the app is
//! locked), NEVER performs synchronous disk or SQLite I/O on the UI thread during interactive
//! rendering, and NEVER hands an unvalidated `.url` file to the OS default file opener — only
//! strictly validated `http://` and `https://` URLs are passed to `tx.open_url`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use phoenix_core::ItemId;
use phoenix_core::bookmark::{
    BookmarkError, ParsedBookmark, is_url_ext, parse_url_shortcut_file, validate_http_url,
};
use phoenix_protocol::ItemSummary;

use rune::Tx;

use crate::library::LiveLibrary;
use crate::state::DesktopState;

const BOOKMARK_CACHE_MAX_ENTRIES: usize = 256;
const BOOKMARK_QUEUE_MAX_ENTRIES: usize = 256;
/// How long an interactive async lookup waits before re-checking a missing `.url` file on disk
/// so missing items never spin the worker every frame while newly arrived files are still found.
const MISSING_RECHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Resolved preview state for a `.url` web bookmark item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookmarkLookup {
    /// Successfully parsed and validated `http://` or `https://` bookmark.
    Ready(ParsedBookmark),
    /// Shortcut exists (or carries a URL) that failed parsing or uses a disallowed scheme.
    Invalid(BookmarkError),
    /// Shortcut file is absent and no valid fallback URL is available.
    Missing,
    /// Item belongs to a locked folder (or the app itself is locked); contents are withheld.
    Locked,
}

#[derive(Clone)]
struct CachedEntry {
    path: Option<PathBuf>,
    modified: Option<SystemTime>,
    result: BookmarkLookup,
}

struct BookmarkJob {
    lib_key: Option<PathBuf>,
    id: ItemId,
    lib: Option<Arc<LiveLibrary>>,
    known_path: Option<PathBuf>,
    clear_gen: u64,
    waker: rune::Waker,
}

#[derive(Default)]
struct BookmarkCache {
    library: Option<PathBuf>,
    entries: HashMap<ItemId, CachedEntry>,
    order: VecDeque<ItemId>,
    missing_checked_at: HashMap<ItemId, Instant>,
    pending: VecDeque<BookmarkJob>,
    queued_or_in_flight: HashSet<ItemId>,
    worker_started: bool,
}

impl BookmarkCache {
    fn reset_if_library_changed(&mut self, key: &Option<PathBuf>) {
        if &self.library != key {
            self.library = key.clone();
            self.entries.clear();
            self.order.clear();
            self.missing_checked_at.clear();
            self.pending.clear();
            self.queued_or_in_flight.clear();
        }
    }

    fn insert(&mut self, id: ItemId, entry: CachedEntry) {
        self.missing_checked_at.remove(&id);
        if self.entries.contains_key(&id) {
            self.order.retain(|k| *k != id);
        } else {
            while self.entries.len() >= BOOKMARK_CACHE_MAX_ENTRIES {
                if let Some(old) = self.order.pop_front() {
                    self.entries.remove(&old);
                } else {
                    break;
                }
            }
        }
        self.entries.insert(id, entry);
        self.order.push_back(id);
    }
}

#[cfg(test)]
type BeforeParseHook = Box<dyn FnMut(ItemId) + Send>;

struct BookmarkPipeline {
    state: Mutex<BookmarkCache>,
    condvar: Condvar,
    clear_gen: AtomicU64,
    completion_epoch: AtomicU64,
    #[cfg(test)]
    before_parse_hook: Mutex<Option<BeforeParseHook>>,
}

impl BookmarkPipeline {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(BookmarkCache::default()),
            condvar: Condvar::new(),
            clear_gen: AtomicU64::new(0),
            completion_epoch: AtomicU64::new(0),
            #[cfg(test)]
            before_parse_hook: Mutex::new(None),
        })
    }
}

#[cfg(not(test))]
static BOOKMARK_PIPELINE: OnceLock<Arc<BookmarkPipeline>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_BOOKMARK_PIPELINE: Arc<BookmarkPipeline> = BookmarkPipeline::new();
}

fn pipeline() -> Arc<BookmarkPipeline> {
    #[cfg(not(test))]
    {
        Arc::clone(BOOKMARK_PIPELINE.get_or_init(BookmarkPipeline::new))
    }
    #[cfg(test)]
    {
        TEST_BOOKMARK_PIPELINE.with(Arc::clone)
    }
}

fn ensure_worker_started(pipe: &Arc<BookmarkPipeline>, guard: &mut BookmarkCache) {
    if guard.worker_started {
        return;
    }
    guard.worker_started = true;
    let bg = Arc::clone(pipe);
    let spawned = std::thread::Builder::new()
        .name("suzaku-bookmark-preview".into())
        .spawn(move || bookmark_worker(bg));
    if spawned.is_err() {
        guard.worker_started = false;
    }
}

fn bookmark_worker(pipe: Arc<BookmarkPipeline>) {
    loop {
        let job = {
            let mut guard = pipe.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = guard.pending.pop_back() {
                    break job;
                }
                guard = pipe.condvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        if pipe.clear_gen.load(Ordering::Acquire) != job.clear_gen {
            // `clear_cache()` already cleared `queued_or_in_flight`; do NOT remove `job.id` here
            // or a stale worker job could evict a newer job's dedup entry for the same item.
            continue;
        }

        #[cfg(test)]
        {
            let hook = pipe
                .before_parse_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(mut f) = hook {
                f(job.id);
            }
        }

        let resolved_path = job.known_path.or_else(|| {
            job.lib
                .as_deref()
                .and_then(|lib| lib.original_asset(job.id))
                .filter(|path| path_is_url_file(path))
        });

        let (entry, found_on_disk) = match resolved_path {
            Some(url_path) => {
                let modified = file_mtime(&url_path);
                let result = match parse_url_shortcut_file(&url_path) {
                    Ok(b) => BookmarkLookup::Ready(b),
                    Err(err) => BookmarkLookup::Invalid(err),
                };
                (
                    Some(CachedEntry {
                        path: Some(url_path),
                        modified,
                        result,
                    }),
                    true,
                )
            }
            None => (None, false),
        };

        let mut should_wake = false;
        {
            let mut guard = pipe.state.lock().unwrap_or_else(|e| e.into_inner());
            if pipe.clear_gen.load(Ordering::Acquire) == job.clear_gen
                && guard.library == job.lib_key
            {
                guard.queued_or_in_flight.remove(&job.id);
                if let Some(cached) = entry {
                    guard.insert(job.id, cached);
                    should_wake = true;
                } else if !found_on_disk {
                    if guard.missing_checked_at.len() >= BOOKMARK_CACHE_MAX_ENTRIES {
                        let now = Instant::now();
                        guard
                            .missing_checked_at
                            .retain(|_, at| now.duration_since(*at) < MISSING_RECHECK_INTERVAL);
                        if guard.missing_checked_at.len() >= BOOKMARK_CACHE_MAX_ENTRIES {
                            guard.missing_checked_at.clear();
                        }
                    }
                    guard.missing_checked_at.insert(job.id, Instant::now());
                }
            }
        }

        if should_wake {
            pipe.completion_epoch.fetch_add(1, Ordering::Release);
            (job.waker)();
        }
    }
}

/// Returns `true` when at least one background `.url` bookmark parse finished since `last_seen`.
pub fn poll_bookmark_preview_epoch(last_seen: &mut u64) -> bool {
    let now = pipeline().completion_epoch.load(Ordering::Acquire);
    if now != *last_seen {
        *last_seen = now;
        true
    } else {
        false
    }
}

/// Clears the parsed bookmark cache and invalidates any in-flight background parses (called on
/// app lock, folder relock, library switch, and in tests so locked or previous-library URLs never
/// linger in memory).
pub fn clear_cache() {
    let pipe = pipeline();
    pipe.clear_gen.fetch_add(1, Ordering::AcqRel);
    let mut guard = pipe.state.lock().unwrap_or_else(|e| e.into_inner());
    guard.library = None;
    guard.entries.clear();
    guard.order.clear();
    guard.missing_checked_at.clear();
    guard.pending.clear();
    guard.queued_or_in_flight.clear();
}

/// Number of entries currently resident in the parsed bookmark cache (used in privacy tests).
#[cfg(test)]
pub fn cache_len() -> usize {
    pipeline()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .len()
}

/// Returns `true` when `path` points to a `.url` shortcut file.
pub fn path_is_url_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(is_url_ext)
}

/// Pure in-RAM predicate identifying whether `id` is a `.url` web bookmark across grid, viewer,
/// and inspector surfaces (checking item summary, loaded detail, inspector original path, and
/// resident media map — NEVER touching SQLite or disk on the UI thread).
pub fn is_bookmark_item(state: &DesktopState, id: ItemId) -> bool {
    if let Some(item) = state.store.get_by_id(id) {
        if is_url_ext(&item.ext) {
            return true;
        }
        if !item.ext.trim().is_empty() {
            return false;
        }
    }
    if let Some(detail) = state
        .selected_item_detail
        .as_ref()
        .filter(|detail| detail.id == id)
    {
        if is_url_ext(&detail.ext) {
            return true;
        }
        if let Some(path) = state
            .inspector_extra
            .as_ref()
            .and_then(|extra| extra.original_path.as_deref())
        {
            return path_is_url_file(path);
        }
        if !detail.ext.trim().is_empty() {
            return false;
        }
    }
    state
        .item_media_paths
        .get(&id)
        .is_some_and(|(path, _)| path_is_url_file(path))
}

/// Fast non-mutating privacy check used during grid and viewer rendering.
pub fn is_item_locked_for_preview(state: &DesktopState, item: &ItemSummary) -> bool {
    if state.is_locked() {
        return true;
    }
    let locked_folders = state.locked_folder_ids_set();
    if locked_folders.is_empty() {
        return false;
    }
    if state
        .active_folder
        .is_some_and(|fid| locked_folders.contains(&fid))
    {
        return true;
    }
    if item.folders.iter().any(|fid| locked_folders.contains(fid)) {
        return true;
    }
    if state.selected_item_detail.as_ref().is_some_and(|detail| {
        detail.id == item.id
            && detail
                .folders
                .iter()
                .any(|fid| locked_folders.contains(fid))
    }) {
        return true;
    }
    false
}

/// Pure in-RAM `.url` path lookup (no SQLite, no disk I/O).
fn resolve_url_file_path_cached(state: &DesktopState, id: ItemId) -> Option<PathBuf> {
    if state
        .selected_item_detail
        .as_ref()
        .is_some_and(|detail| detail.id == id)
        && let Some(path) = state
            .inspector_extra
            .as_ref()
            .and_then(|extra| extra.original_path.as_ref())
        && path_is_url_file(path)
    {
        return Some(path.clone());
    }
    if let Some((path, _)) = state.item_media_paths.get(&id)
        && path_is_url_file(path)
    {
        return Some(path.clone());
    }
    None
}

/// Resolves the `.url` file path on disk for `id`, without reading or parsing it.
/// Used only by explicit user actions (browser launch) and headless synchronous tests.
fn resolve_url_file_path(state: &DesktopState, id: ItemId) -> Option<PathBuf> {
    if let Some(path) = resolve_url_file_path_cached(state, id) {
        return Some(path);
    }
    if let Some(path) = state.file_action_path(id)
        && path_is_url_file(&path)
    {
        return Some(path);
    }
    None
}

fn fallback_detail_url(state: &DesktopState, id: ItemId) -> Option<BookmarkLookup> {
    let raw = state
        .selected_item_detail
        .as_ref()
        .filter(|detail| detail.id == id)
        .and_then(|detail| detail.url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(match validate_http_url(raw) {
        Ok(parsed) => BookmarkLookup::Ready(parsed),
        Err(err) => BookmarkLookup::Invalid(err),
    })
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
}

/// Looks up the parsed bookmark preview for `item`, respecting locked-folder privacy and caching
/// parsed `.url` files in a bounded LRU so grid/viewer painting stays fast.
///
/// In interactive desktop sessions (`state.waker.is_some()`), NEVER touches the filesystem or
/// SQLite on the UI thread: cache misses are resolved and parsed on a dedicated background worker
/// thread and delivered via `waker` + [`poll_bookmark_preview_epoch`]. Headless snapshots and
/// unit tests (`state.waker.is_none()`) resolve synchronously and deterministically.
pub fn lookup_bookmark(state: &DesktopState, item: &ItemSummary) -> BookmarkLookup {
    if is_item_locked_for_preview(state, item) {
        return BookmarkLookup::Locked;
    }

    let lib_key = state.live_library.as_ref().map(|lib| lib.db_path.clone());
    let pipe = pipeline();

    if let Some(waker) = state.waker.clone() {
        let fallback = fallback_detail_url(state, item.id);
        let mut guard = pipe.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.reset_if_library_changed(&lib_key);
        if let Some(cached) = guard.entries.get(&item.id) {
            return cached.result.clone();
        }
        let recently_missing = guard
            .missing_checked_at
            .get(&item.id)
            .is_some_and(|at| at.elapsed() < MISSING_RECHECK_INTERVAL);
        if !recently_missing && guard.queued_or_in_flight.insert(item.id) {
            if guard.pending.len() >= BOOKMARK_QUEUE_MAX_ENTRIES
                && let Some(dropped) = guard.pending.pop_front()
            {
                guard.queued_or_in_flight.remove(&dropped.id);
            }
            let clear_gen = pipe.clear_gen.load(Ordering::Acquire);
            guard.pending.push_back(BookmarkJob {
                lib_key,
                id: item.id,
                lib: state.live_library.clone(),
                known_path: resolve_url_file_path_cached(state, item.id),
                clear_gen,
                waker,
            });
            ensure_worker_started(&pipe, &mut guard);
            pipe.condvar.notify_one();
        }
        return fallback.unwrap_or(BookmarkLookup::Missing);
    }

    let cached_entry = {
        let mut guard = pipe.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.reset_if_library_changed(&lib_key);
        guard.entries.get(&item.id).cloned()
    };

    // Headless/synchronous path: if we already resolved an on-disk `.url` path and its mtime has
    // not changed, return immediately. Never permanently cache `Missing` (`path == None`), so a
    // `.url` file that arrives later on disk is discovered without requiring a restart.
    if let Some(cached) = &cached_entry
        && let Some(path) = &cached.path
        && file_mtime(path) == cached.modified
    {
        return cached.result.clone();
    }

    let path = resolve_url_file_path(state, item.id);
    let (modified, result) = match &path {
        Some(url_path) => {
            let mtime = file_mtime(url_path);
            let parsed = match parse_url_shortcut_file(url_path) {
                Ok(b) => BookmarkLookup::Ready(b),
                Err(err) => BookmarkLookup::Invalid(err),
            };
            (mtime, parsed)
        }
        None => {
            return fallback_detail_url(state, item.id).unwrap_or(BookmarkLookup::Missing);
        }
    };

    {
        let mut guard = pipe.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.reset_if_library_changed(&lib_key);
        guard.insert(
            item.id,
            CachedEntry {
                path,
                modified,
                result: result.clone(),
            },
        );
    }
    result
}

/// Safely launches a `.url` web bookmark in the OS default browser.
///
/// Enforces:
/// 1. App lock and locked-folder privacy (fails closed without reading the `.url` file).
/// 2. Read-Only Mode compatibility (browser launch is read-only and always allowed).
/// 3. Fresh bounded `.url` parsing + strict `http://` / `https://` scheme validation before
///    calling `tx.open_url`. Never calls `tx.open_path` on a `.url` file.
pub fn open_bookmark_in_browser(state: &mut DesktopState, tx: &mut Tx, id: ItemId) {
    if state.is_locked() {
        return;
    }
    if state.reject_if_item_locked(id, "open this bookmark") {
        return;
    }

    let parsed = match resolve_url_file_path(state, id) {
        Some(path) => parse_url_shortcut_file(&path),
        None => match state
            .selected_item_detail
            .as_ref()
            .filter(|detail| detail.id == id)
            .and_then(|detail| detail.url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => validate_http_url(raw),
            None => {
                state.status_toast = Some("Bookmark file is missing from disk".to_string());
                return;
            }
        },
    };

    match parsed {
        Ok(bookmark) => {
            if bookmark.scheme != "http" && bookmark.scheme != "https" {
                state.status_toast =
                    Some(BookmarkError::DisallowedScheme(bookmark.scheme).to_string());
                return;
            }
            state.status_toast = Some(match tx.open_url(&bookmark.url) {
                Ok(()) => format!("Opening {} in browser", bookmark.host),
                Err(_) => format!("Couldn't open {} in browser", bookmark.host),
            });
        }
        Err(err) => {
            state.status_toast = Some(err.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{ContentRating, Folder, FolderId, MediaKind};
    use std::sync::atomic::AtomicBool;

    fn url_item(id: u32, folders: Vec<FolderId>) -> ItemSummary {
        ItemSummary {
            id: ItemId(id),
            name: format!("Bookmark {id}"),
            ext: "url".into(),
            kind: MediaKind::Other,
            size_bytes: 64,
            width: 0,
            height: 0,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: true,
            folders,
            thumbhash: None,
            palettes: Vec::new(),
        }
    }

    #[test]
    fn interactive_lookup_bookmark_is_async_and_respects_clear_cache_and_locks() {
        clear_cache();
        let dir =
            std::env::temp_dir().join(format!("suzaku-async-bookmark-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let url_path = dir.join("async.url");
        std::fs::write(
            &url_path,
            "[InternetShortcut]\r\nURL=https://example.org/docs\r\n",
        )
        .unwrap();

        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = Arc::clone(&woke);
        let mut state = DesktopState {
            waker: Some(Arc::new(move || {
                woke_flag.store(true, Ordering::Release);
            })),
            ..DesktopState::default()
        };
        let item = url_item(501, Vec::new());
        state
            .item_media_paths
            .insert(ItemId(501), (url_path.clone(), 0));
        let _ = state.poll_bookmark_preview_epoch();

        // First call in interactive mode does NOT block on disk; returns Missing while the
        // background worker parses the `.url` shortcut.
        let initial = lookup_bookmark(&state, &item);
        assert_eq!(initial, BookmarkLookup::Missing);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !woke.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            woke.load(Ordering::Acquire),
            "background bookmark worker must wake UI upon parse completion"
        );
        assert!(
            state.poll_bookmark_preview_epoch(),
            "poll_bookmark_preview_epoch must return true after completion"
        );
        assert!(
            !state.poll_bookmark_preview_epoch(),
            "poll_bookmark_preview_epoch must return false once drained"
        );

        // Subsequent UI frame reads straight from RAM cache with zero disk I/O.
        match lookup_bookmark(&state, &item) {
            BookmarkLookup::Ready(parsed) => assert_eq!(parsed.host, "example.org"),
            other => panic!("expected Ready from RAM cache, got {other:?}"),
        }
        assert_eq!(cache_len(), 1);

        // Clearing cache removes all entries immediately, and locked folders always fail closed.
        clear_cache();
        assert_eq!(cache_len(), 0);
        state.folders.push(Folder {
            id: FolderId(99),
            eagle_id: None,
            parent_id: None,
            name: "Locked".into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 1,
            eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
        });
        state.touch_folder_tree();
        let locked_item = url_item(501, vec![FolderId(99)]);
        assert_eq!(
            lookup_bookmark(&state, &locked_item),
            BookmarkLookup::Locked
        );
        assert_eq!(cache_len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
        clear_cache();
    }

    #[test]
    fn is_bookmark_item_is_pure_ram_and_never_touches_disk_for_non_bookmarks() {
        let mut state = DesktopState::default();
        let png = ItemSummary {
            id: ItemId(7),
            name: "photo".into(),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 1024,
            width: 800,
            height: 600,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: true,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        };
        state.set_window_items(vec![png]);
        assert!(!is_bookmark_item(&state, ItemId(7)));

        let bm = url_item(8, Vec::new());
        state.set_window_items(vec![bm]);
        assert!(is_bookmark_item(&state, ItemId(8)));
    }

    #[test]
    fn clear_cache_discards_in_flight_bookmark_parse_without_waking_or_clobbering_newer_job() {
        clear_cache();
        let dir = std::env::temp_dir().join(format!(
            "suzaku-bookmark-inflight-clear-gen-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let secret_url = dir.join("secret.url");
        std::fs::write(
            &secret_url,
            "[InternetShortcut]\r\nURL=https://secret.example.org/vault\r\n",
        )
        .unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let pipe = pipeline();
        *pipe.before_parse_hook.lock().unwrap() = Some(Box::new(move |id| {
            let _ = entered_tx.send(id);
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        }));

        let woke = Arc::new(AtomicBool::new(false));
        let woke_flag = Arc::clone(&woke);
        let mut state = DesktopState {
            waker: Some(Arc::new(move || {
                woke_flag.store(true, Ordering::Release);
            })),
            ..DesktopState::default()
        };
        let item = url_item(601, Vec::new());
        state
            .item_media_paths
            .insert(ItemId(601), (secret_url.clone(), 0));
        let _ = state.poll_bookmark_preview_epoch();

        // Enqueue the first job; worker dequeues it and pauses inside `before_parse_hook`.
        assert_eq!(lookup_bookmark(&state, &item), BookmarkLookup::Missing);
        assert_eq!(
            entered_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("worker entered before_parse_hook"),
            ItemId(601)
        );

        // Simulate locking the folder / app while the job is in flight.
        clear_cache();
        // Release the stale in-flight job so it finishes parsing the old file.
        release_tx.send(()).unwrap();
        // Give the worker a brief moment to complete the stale job and inspect `clear_gen`.
        std::thread::sleep(Duration::from_millis(50));

        assert_eq!(
            cache_len(),
            0,
            "stale in-flight parse across clear_cache() must NOT populate the cache"
        );
        assert!(
            !woke.load(Ordering::Acquire),
            "stale in-flight parse across clear_cache() must NOT wake the UI"
        );
        assert!(
            !state.poll_bookmark_preview_epoch(),
            "stale in-flight parse across clear_cache() must NOT advance completion_epoch"
        );

        // Now verify Polish #1: if a newer job for the same item is queued after `clear_cache()`
        // while an older job is still in flight, the stale job must NOT clobber the newer job's
        // `queued_or_in_flight` dedup entry when it exits.
        let fresh_url = dir.join("fresh.url");
        std::fs::write(
            &fresh_url,
            "[InternetShortcut]\r\nURL=https://fresh.example.org/public\r\n",
        )
        .unwrap();
        let (entered2_tx, entered2_rx) = std::sync::mpsc::channel();
        let (release2_tx, release2_rx) = std::sync::mpsc::channel();
        *pipe.before_parse_hook.lock().unwrap() = Some(Box::new(move |id| {
            let _ = entered2_tx.send(id);
            let _ = release2_rx.recv_timeout(Duration::from_secs(5));
        }));
        assert_eq!(lookup_bookmark(&state, &item), BookmarkLookup::Missing);
        assert_eq!(
            entered2_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("worker entered second hook"),
            ItemId(601)
        );
        clear_cache();
        state.item_media_paths.insert(ItemId(601), (fresh_url, 0));
        // Enqueue the newer job while the older one is still blocked in `before_parse_hook`.
        assert_eq!(lookup_bookmark(&state, &item), BookmarkLookup::Missing);
        assert!(
            pipe.state
                .lock()
                .unwrap()
                .queued_or_in_flight
                .contains(&ItemId(601)),
            "newer job must be tracked in queued_or_in_flight"
        );
        // Release the older stale job; the newer job then runs and resolves `fresh.example.org`.
        release2_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !woke.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(woke.load(Ordering::Acquire));
        match lookup_bookmark(&state, &item) {
            BookmarkLookup::Ready(parsed) => assert_eq!(parsed.host, "fresh.example.org"),
            other => panic!("expected Ready(fresh.example.org), got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
        clear_cache();
    }
}
