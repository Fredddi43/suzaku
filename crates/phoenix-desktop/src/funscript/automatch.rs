//! 3-Stage Auto-Matcher and Bidirectional Compilation/Single Recutter.
//!
//! - **Stage 1 (1:1 Match + Trim/FPS Calibration):** matches unmatched pool scripts against
//!   unlocked library videos using normalized creator/series/title tokens, folder/tag affinity,
//!   variant conflict penalties, date proximity, and duration agreement (plus Stage 3 calibration
//!   for trimmed/drifted 1:1 matches).
//! - **Stage 2 (Video↔Video Sub-Clip Bridge):** lazily computes cached audiovisual signatures
//!   (`funscript_video_sigs`) via `FfmpegVideoPipeline` and finds exact `V_single ⊂ V_comp`
//!   containment to stitch partial/full compilations forward AND slice singles in reverse.
//! - **Stage 3 (Direct Script↔Video Alignment):** when only one video side exists, aligns script
//!   boundaries + 10 Hz speed envelopes against compilation cuts/motion/audio and solves 1D
//!   weighted interval scheduling (DP) to auto-commit high-margin placements or queue moderate
//!   candidates in `funscript_review_queue`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use phoenix_core::{FolderId, ItemId, now_ms};
use phoenix_db::funscript::{
    PoolScriptRow, PoolStats, ReviewProposal, VideoSigRow, get_link, get_pool_script,
    get_video_sig, list_pool_scripts, list_pool_siblings_by_group,
};
use phoenix_media::funscript::{
    self, Funscript, MAIN_AXIS, SuzakuSegment,
    normalize::{self, ParsedName},
    recut::{self, StitchSource, WeightedInterval},
    video_sig::{self, VideoSignature},
};
use phoenix_media::video::FfmpegVideoPipeline;

use crate::library::LiveLibrary;

use super::pool;

/// Live background auto-matcher snapshot displayed in the Funscript RunnerPanel.
#[derive(Debug, Clone, Default)]
pub struct AutoMatchSnapshot {
    pub running: bool,
    pub status_line: String,
    pub stats: PoolStats,
    pub reviews: Vec<ReviewProposal>,
}

struct Coordinator {
    snapshot: AutoMatchSnapshot,
    queued_rerun: bool,
    pending_focus: Vec<ItemId>,
    pending_lib: Option<Arc<LiveLibrary>>,
    pending_wake: Option<rune::Waker>,
    active_db_path: Option<PathBuf>,
    allow_writes: bool,
    snapshot_epoch: u64,
    stats_refresh_in_flight: bool,
    last_stats_key: Option<(PathBuf, Vec<u32>, u64)>,
    cancel: Arc<AtomicBool>,
}

fn coordinator() -> &'static Mutex<Coordinator> {
    static COORD: OnceLock<Mutex<Coordinator>> = OnceLock::new();
    COORD.get_or_init(|| {
        Mutex::new(Coordinator {
            snapshot: AutoMatchSnapshot::default(),
            queued_rerun: false,
            pending_focus: Vec::new(),
            pending_lib: None,
            pending_wake: None,
            active_db_path: None,
            allow_writes: true,
            snapshot_epoch: 0,
            stats_refresh_in_flight: false,
            last_stats_key: None,
            cancel: Arc::new(AtomicBool::new(false)),
        })
    })
}

pub fn snapshot() -> AutoMatchSnapshot {
    coordinator()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot
        .clone()
}

/// Returns the current snapshot epoch (captured on the UI thread before spawning background
/// operations whose completion refreshes cached stats/reviews).
pub fn current_epoch() -> u64 {
    coordinator()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot_epoch
}

/// Synchronizes UI-thread runtime state (`allow_writes = plugin_enabled && !read_only` and the
/// active library DB path). Cancels any in-flight scan when writes become disallowed or the active
/// library changes/closes, and prevents stale background workers from hijacking `active_db_path`.
pub fn sync_runtime_state(allow_writes: bool, active_db: Option<&Path>) {
    let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
    apply_runtime_state(&mut c, allow_writes, active_db);
}

fn apply_runtime_state(c: &mut Coordinator, allow_writes: bool, active_db: Option<&Path>) {
    if c.active_db_path.as_deref() != active_db {
        if c.active_db_path.is_some() {
            c.cancel.store(true, Ordering::Release);
            c.queued_rerun = false;
            c.pending_focus.clear();
            c.pending_lib = None;
            c.pending_wake = None;
            c.snapshot_epoch = c.snapshot_epoch.wrapping_add(1);
            c.snapshot.stats = PoolStats::default();
            c.snapshot.reviews.clear();
            c.snapshot.status_line.clear();
            c.last_stats_key = None;
        }
        c.active_db_path = active_db.map(Path::to_path_buf);
    }
    if c.allow_writes != allow_writes {
        c.allow_writes = allow_writes;
        if !allow_writes {
            c.cancel.store(true, Ordering::Release);
            c.queued_rerun = false;
            c.pending_focus.clear();
            c.pending_lib = None;
            c.pending_wake = None;
        }
    }
}

/// Immediately clears cached pool stats & review queue (called on App Lock or folder lock-state
/// change so locked vault metadata never lingers on screen or gets overwritten by in-flight work).
pub fn clear_cached_state() {
    let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
    c.snapshot_epoch = c.snapshot_epoch.wrapping_add(1);
    c.snapshot.stats = PoolStats::default();
    c.snapshot.reviews.clear();
    c.snapshot.status_line.clear();
    c.last_stats_key = None;
}

/// Called on library switch or close: cancels any in-flight scan on the old library, drops queued
/// reruns/focus IDs belonging to the old library, updates `active_db_path`, bumps `snapshot_epoch`,
/// and clears cached stats/reviews so the old worker can never publish or rerun stale items.
pub fn on_library_switched(new_db_path: Option<PathBuf>) {
    let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
    c.cancel.store(true, Ordering::Release);
    c.queued_rerun = false;
    c.pending_focus.clear();
    c.pending_lib = None;
    c.pending_wake = None;
    c.active_db_path = new_db_path;
    c.snapshot_epoch = c.snapshot_epoch.wrapping_add(1);
    c.snapshot.stats = PoolStats::default();
    c.snapshot.reviews.clear();
    c.snapshot.status_line.clear();
    c.last_stats_key = None;
}

/// Called whenever folder lock state changes (unlock or re-lock): clears cached snapshot and
/// forces any subsequent stats refresh to re-query against the new locked folder set.
pub fn on_lock_state_changed() {
    clear_cached_state();
}

/// Signals any in-flight `ffmpeg` signature extraction to terminate promptly (app shutdown)
/// and drops any queued rerun.
pub fn cancel_running() {
    let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
    c.cancel.store(true, Ordering::Release);
    c.queued_rerun = false;
    c.pending_focus.clear();
    c.pending_lib = None;
    c.pending_wake = None;
}

/// Refreshes pool stats & review queue snapshot synchronously from DB (used on worker threads
/// after apply/dismiss review actions). Requires `expected_epoch` captured on the UI thread before
/// the operation started, verifies `active_db_path` matches `lib.db_path` without modifying it,
/// and reads the authoritative locked-folder set directly from `lib`.
pub fn refresh_stats(lib: &LiveLibrary, expected_epoch: u64) {
    {
        let c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
        if c.snapshot_epoch != expected_epoch
            || c.active_db_path.as_deref() != Some(lib.db_path.as_path())
        {
            return;
        }
    }
    let Ok(locked_folders) = lib.effective_locked_folder_ids() else {
        return;
    };
    let stats = lib
        .funscript_pool_stats_excluding_locked(&locked_folders)
        .unwrap_or_default();
    let reviews = lib
        .list_funscript_review_proposals_excluding_locked(30, &locked_folders)
        .unwrap_or_default();
    let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
    publish_direct_stats_refresh(&mut c, &lib.db_path, expected_epoch, stats, reviews);
}

fn publish_direct_stats_refresh(
    c: &mut Coordinator,
    lib_db_path: &Path,
    expected_epoch: u64,
    stats: PoolStats,
    reviews: Vec<ReviewProposal>,
) -> bool {
    if c.snapshot_epoch == expected_epoch && c.active_db_path.as_deref() == Some(lib_db_path) {
        c.snapshot.stats = stats;
        c.snapshot.reviews = reviews;
        c.last_stats_key = None;
        true
    } else {
        false
    }
}

/// Non-blocking stats refresh for the UI poll loop: returns immediately when `(db_path, locked, epoch)`
/// is unchanged or a refresh is already running, and runs SQLite queries on a worker thread.
pub fn request_stats_refresh(
    lib: &Arc<LiveLibrary>,
    locked_folders: &[FolderId],
    wake: Option<rune::Waker>,
) {
    let mut sorted_locked: Vec<u32> = locked_folders.iter().map(|f| f.0).collect();
    sorted_locked.sort_unstable();
    sorted_locked.dedup();
    let (should_spawn, epoch) = {
        let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
        if c.active_db_path.is_none() {
            c.active_db_path = Some(lib.db_path.clone());
        }
        let key = (lib.db_path.clone(), sorted_locked, c.snapshot_epoch);
        if c.stats_refresh_in_flight || c.last_stats_key.as_ref() == Some(&key) {
            (false, c.snapshot_epoch)
        } else {
            c.stats_refresh_in_flight = true;
            c.last_stats_key = Some(key);
            (true, c.snapshot_epoch)
        }
    };
    if !should_spawn {
        return;
    }
    let lib = Arc::clone(lib);
    let locked = locked_folders.to_vec();
    let _ = std::thread::Builder::new()
        .name("suzaku-funscript-stats".into())
        .spawn(move || {
            let stats = lib
                .funscript_pool_stats_excluding_locked(&locked)
                .unwrap_or_default();
            let reviews = lib
                .list_funscript_review_proposals_excluding_locked(30, &locked)
                .unwrap_or_default();
            let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
            publish_stats_refresh_outcome(&mut c, &lib.db_path, epoch, stats, reviews);
            drop(c);
            if let Some(w) = wake {
                w();
            }
        });
}

fn publish_stats_refresh_outcome(
    c: &mut Coordinator,
    lib_db_path: &Path,
    epoch: u64,
    stats: PoolStats,
    reviews: Vec<ReviewProposal>,
) -> bool {
    c.stats_refresh_in_flight = false;
    let same_lib = c.active_db_path.is_none() || c.active_db_path.as_deref() == Some(lib_db_path);
    if c.snapshot_epoch == epoch && same_lib {
        c.snapshot.stats = stats;
        c.snapshot.reviews = reviews;
        true
    } else {
        // Lock state or library changed while querying; drop stale result and allow re-query.
        c.last_stats_key = None;
        false
    }
}

struct ScanIterationOutcome {
    start_epoch: u64,
    post_epoch: u64,
    publish_payload: Option<(PoolStats, Vec<ReviewProposal>)>,
    status_line: String,
}

/// Checks whether a background worker may begin work for `current_lib_db_path`.
/// Returns `None` without touching `pending_focus` if the iteration was already cancelled,
/// writes were disabled, or the active library changed before the worker started.
fn begin_scan_iteration(
    c: &mut Coordinator,
    current_lib_db_path: &Path,
    current_cancel: &AtomicBool,
) -> Option<(Vec<ItemId>, u64)> {
    if !c.allow_writes
        || current_cancel.load(Ordering::Acquire)
        || c.active_db_path.as_deref() != Some(current_lib_db_path)
    {
        return None;
    }
    Some((std::mem::take(&mut c.pending_focus), c.snapshot_epoch))
}

/// Applies the result of one background scan iteration under the coordinator lock and returns
/// the next `(library, wake, cancel)` to run if a rerun was queued.
fn finish_scan_iteration(
    c: &mut Coordinator,
    current_lib: &Arc<LiveLibrary>,
    current_wake: &Option<rune::Waker>,
    current_cancel: &Arc<AtomicBool>,
    outcome: ScanIterationOutcome,
) -> Option<(Arc<LiveLibrary>, Option<rune::Waker>, Arc<AtomicBool>)> {
    let still_same_lib = c.active_db_path.as_deref() == Some(current_lib.db_path.as_path());
    let was_cancelled = current_cancel.load(Ordering::Acquire);
    if still_same_lib
        && !was_cancelled
        && c.snapshot_epoch == outcome.post_epoch
        && let Some((stats, reviews)) = outcome.publish_payload
    {
        c.snapshot.stats = stats;
        c.snapshot.reviews = reviews;
        if c.snapshot_epoch == outcome.start_epoch {
            c.snapshot.status_line = outcome.status_line;
        }
    }
    // Always invalidate the UI stats key so the next poll can re-query if needed.
    c.last_stats_key = None;

    if c.queued_rerun && c.allow_writes {
        c.queued_rerun = false;
        let next_lib = c.pending_lib.take();
        let next_wake = c.pending_wake.take();
        if let Some(new_lib) = next_lib {
            if c.active_db_path.as_deref() == Some(new_lib.db_path.as_path()) {
                let fresh_cancel = Arc::new(AtomicBool::new(false));
                c.cancel = Arc::clone(&fresh_cancel);
                c.snapshot.status_line = "Scanning & matching funscripts…".to_string();
                Some((new_lib, next_wake, fresh_cancel))
            } else {
                c.pending_focus.clear();
                c.snapshot.running = false;
                None
            }
        } else if !was_cancelled && still_same_lib {
            Some((
                Arc::clone(current_lib),
                current_wake.clone(),
                Arc::clone(current_cancel),
            ))
        } else {
            c.pending_focus.clear();
            c.snapshot.running = false;
            None
        }
    } else {
        c.queued_rerun = false;
        c.pending_lib = None;
        c.pending_wake = None;
        c.pending_focus.clear();
        c.snapshot.running = false;
        None
    }
}

/// UI-thread entry point: launches a serialized background pass (legacy absorption + Stage 1/2/3
/// matching) for the currently open writable library. Updates `active_db_path` and cancels/replaces
/// any in-flight scan on a previous library.
pub fn trigger_background_scan(
    lib: Arc<LiveLibrary>,
    focus_videos: Vec<ItemId>,
    wake: Option<rune::Waker>,
) {
    trigger_background_scan_impl(lib, focus_videos, wake, true);
}

/// Background-worker entry point (watched script folder, async pool ingest): only launches or
/// queues a scan if writes are currently allowed AND `lib.db_path` still matches the active
/// library in `Coordinator`. Never hijacks `active_db_path` back to a closed or previous library.
pub fn trigger_background_scan_if_active(
    lib: Arc<LiveLibrary>,
    focus_videos: Vec<ItemId>,
    wake: Option<rune::Waker>,
) {
    trigger_background_scan_impl(lib, focus_videos, wake, false);
}

fn prepare_scan_trigger(
    c: &mut Coordinator,
    lib: &Arc<LiveLibrary>,
    focus_videos: Vec<ItemId>,
    wake: &Option<rune::Waker>,
    allow_takeover: bool,
) -> Option<(bool, Arc<AtomicBool>)> {
    if allow_takeover {
        c.allow_writes = true;
        let switched_lib = c
            .active_db_path
            .as_deref()
            .is_some_and(|p| p != lib.db_path.as_path());
        if switched_lib {
            c.cancel.store(true, Ordering::Release);
            c.pending_focus.clear();
            c.pending_lib = None;
            c.pending_wake = None;
            c.snapshot_epoch = c.snapshot_epoch.wrapping_add(1);
            c.snapshot.stats = PoolStats::default();
            c.snapshot.reviews.clear();
            c.snapshot.status_line.clear();
            c.last_stats_key = None;
        } else if c
            .pending_lib
            .as_deref()
            .is_some_and(|p| p.db_path != lib.db_path)
        {
            c.pending_focus.clear();
        }
        c.active_db_path = Some(lib.db_path.clone());
    } else if !c.allow_writes || c.active_db_path.as_deref() != Some(lib.db_path.as_path()) {
        return None;
    }

    for vid in focus_videos {
        if !c.pending_focus.contains(&vid) {
            c.pending_focus.push(vid);
        }
    }
    if c.snapshot.running {
        c.queued_rerun = true;
        c.pending_lib = Some(Arc::clone(lib));
        c.pending_wake = wake.clone();
        Some((false, Arc::clone(&c.cancel)))
    } else {
        let fresh_cancel = Arc::new(AtomicBool::new(false));
        c.cancel = Arc::clone(&fresh_cancel);
        c.pending_lib = None;
        c.pending_wake = None;
        c.snapshot.running = true;
        c.snapshot.status_line = "Scanning & matching funscripts…".to_string();
        Some((true, fresh_cancel))
    }
}

fn trigger_background_scan_impl(
    lib: Arc<LiveLibrary>,
    focus_videos: Vec<ItemId>,
    wake: Option<rune::Waker>,
    allow_takeover: bool,
) {
    let Some((should_spawn, initial_cancel)) = ({
        let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
        prepare_scan_trigger(&mut c, &lib, focus_videos, &wake, allow_takeover)
    }) else {
        return;
    };
    if let Some(w) = &wake {
        w();
    }
    if !should_spawn {
        return;
    }

    let _ = std::thread::Builder::new()
        .name("suzaku-funscript-match".into())
        .spawn(move || {
            let mut current_lib = lib;
            let mut current_wake = wake;
            let mut current_cancel = initial_cancel;
            loop {
                let started = {
                    let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
                    begin_scan_iteration(&mut c, &current_lib.db_path, &current_cancel)
                };
                // If already cancelled / switched / read-only before starting, skip work without
                // stealing `pending_focus` and fall through to `finish_scan_iteration` so any
                // queued `pending_lib` takes over with its `pending_focus` intact.
                let (start_epoch, post_epoch, publish_payload, status_line) =
                    if let Some((run_focus, start_epoch)) = started {
                        // Fail closed: if locked folders cannot be read, skip work for this iteration
                        // without exposing vault rows (while still honoring any queued library switch).
                        if let Ok(locked) = current_lib.effective_locked_folder_ids() {
                            let absorbed =
                                pool::absorb_legacy_funscript_items(&current_lib, &locked);
                            let summary = run_match_pass_cancellable(
                                &current_lib,
                                &run_focus,
                                &locked,
                                &current_cancel,
                            );
                            // Capture `post_epoch` and active-library match BEFORE reading the final
                            // locked-folder set so any concurrent `clear_cached_state()` / re-lock /
                            // App Lock / library switch invalidates publishing.
                            let (post_epoch, is_active_lib) = {
                                let c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
                                (
                                    c.snapshot_epoch,
                                    c.active_db_path.as_deref()
                                        == Some(current_lib.db_path.as_path()),
                                )
                            };
                            let payload = if is_active_lib
                                && !current_cancel.load(Ordering::Acquire)
                                && let Ok(locked_after) = current_lib.effective_locked_folder_ids()
                            {
                                let stats = current_lib
                                    .funscript_pool_stats_excluding_locked(&locked_after)
                                    .unwrap_or_default();
                                let reviews = current_lib
                                    .list_funscript_review_proposals_excluding_locked(
                                        30,
                                        &locked_after,
                                    )
                                    .unwrap_or_default();
                                Some((stats, reviews))
                            } else {
                                None
                            };
                            let status_line = if absorbed > 0 {
                                format!(
                                    "Absorbed {absorbed} legacy scripts · {}",
                                    summary.format_line()
                                )
                            } else {
                                summary.format_line()
                            };
                            (start_epoch, post_epoch, payload, status_line)
                        } else {
                            let post_epoch = coordinator()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .snapshot_epoch;
                            (start_epoch, post_epoch, None, String::new())
                        }
                    } else {
                        let epoch = coordinator()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .snapshot_epoch;
                        (epoch, epoch, None, String::new())
                    };

                let next = {
                    let mut c = coordinator().lock().unwrap_or_else(|e| e.into_inner());
                    finish_scan_iteration(
                        &mut c,
                        &current_lib,
                        &current_wake,
                        &current_cancel,
                        ScanIterationOutcome {
                            start_epoch,
                            post_epoch,
                            publish_payload,
                            status_line,
                        },
                    )
                };
                if let Some(w) = &current_wake {
                    w();
                }
                if let Some((next_lib, next_wake, next_cancel)) = next {
                    current_lib = next_lib;
                    current_wake = next_wake;
                    current_cancel = next_cancel;
                } else {
                    break;
                }
            }
        });
}

/// Summary of one auto-match pass.
#[derive(Debug, Clone, Default)]
pub struct MatchPassSummary {
    pub matched_1to1: usize,
    pub stitched_comps: usize,
    pub sliced_singles: usize,
    pub queued_reviews: usize,
}

impl MatchPassSummary {
    pub fn format_line(&self) -> String {
        let mut parts = Vec::new();
        if self.matched_1to1 > 0 {
            parts.push(format!("{} matched", self.matched_1to1));
        }
        if self.stitched_comps > 0 {
            parts.push(format!("{} stitched", self.stitched_comps));
        }
        if self.sliced_singles > 0 {
            parts.push(format!("{} sliced", self.sliced_singles));
        }
        if self.queued_reviews > 0 {
            parts.push(format!("{} for review", self.queued_reviews));
        }
        if parts.is_empty() {
            "Up to date".to_string()
        } else {
            format!("Last scan: {}", parts.join(" · "))
        }
    }
}

#[derive(Debug, Clone)]
struct VideoCandidate {
    id: ItemId,
    name: String,
    duration_ms: u64,
    folder_names_lower: Vec<String>,
    tags_lower: Vec<String>,
    parsed: ParsedName,
}

fn load_video_candidates(lib: &LiveLibrary, locked_folders: &[FolderId]) -> Vec<VideoCandidate> {
    let db = lib.aux();
    let conn = db.conn();
    let locked_set: HashSet<u32> = locked_folders.iter().map(|f| f.0).collect();

    // Load folder names + parents to build ancestor chains.
    let mut folder_info: HashMap<u32, (String, Option<u32>)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, name, parent_id FROM folders")
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, u32>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<u32>>(2)?,
            ))
        })
    {
        for (id, name, parent) in rows.flatten() {
            folder_info.insert(id, (name, parent));
        }
    }

    // Load item -> folder_ids map.
    let mut item_folders: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT item_id, folder_id FROM item_folders")
        && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?)))
    {
        for (iid, fid) in rows.flatten() {
            item_folders.entry(iid).or_default().push(fid);
        }
    }

    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, name, duration_ms, tags_text FROM items
         WHERE kind = 'video' AND trashed_at_ms IS NULL
         ORDER BY id DESC",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, u32>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    }) else {
        return out;
    };
    for (raw_id, name, dur_ms, tags_text) in rows.flatten() {
        let fids = item_folders.get(&raw_id);
        if let Some(fids) = fids
            && fids.iter().any(|f| locked_set.contains(f))
        {
            continue;
        }
        let mut folder_names_lower = Vec::new();
        if let Some(fids) = fids {
            for &fid in fids {
                let mut cur = Some(fid);
                let mut depth = 0;
                while let Some(c) = cur {
                    if depth > 12 {
                        break;
                    }
                    depth += 1;
                    if let Some((fname, parent)) = folder_info.get(&c) {
                        let low = funscript::name_key(fname);
                        if !folder_names_lower.contains(&low) {
                            folder_names_lower.push(low);
                        }
                        cur = *parent;
                    } else {
                        break;
                    }
                }
            }
        }
        let tags_lower: Vec<String> = tags_text
            .unwrap_or_default()
            .split_whitespace()
            .map(funscript::name_key)
            .filter(|t| !t.is_empty())
            .collect();
        let parsed = normalize::parse_name(&name, None, None);
        out.push(VideoCandidate {
            id: ItemId(raw_id),
            name,
            duration_ms: dur_ms.unwrap_or(0).max(0) as u64,
            folder_names_lower,
            tags_lower,
            parsed,
        });
    }
    out
}

/// Runs all 3 stages synchronously (called on the background matcher worker or directly in tests).
#[allow(dead_code)]
pub fn run_match_pass(
    lib: &LiveLibrary,
    focus_videos: &[ItemId],
    locked_folders: &[FolderId],
) -> MatchPassSummary {
    let cancel = Arc::new(AtomicBool::new(false));
    run_match_pass_cancellable(lib, focus_videos, locked_folders, &cancel)
}

fn run_match_pass_cancellable(
    lib: &LiveLibrary,
    focus_videos: &[ItemId],
    locked_folders: &[FolderId],
    cancel: &Arc<AtomicBool>,
) -> MatchPassSummary {
    let mut summary = MatchPassSummary::default();
    let videos = load_video_candidates(lib, locked_folders);
    if videos.is_empty() || cancel.load(Ordering::Acquire) {
        return summary;
    }

    // Stage 1: 1:1 matching of unmatched main pool scripts -> library videos.
    run_stage1_one_to_one(lib, &videos, cancel, &mut summary);

    // Stage 2: Video↔Video sub-clip bridge (bidirectional forward stitch + reverse split).
    let pipeline = FfmpegVideoPipeline::new();
    let has_ffmpeg = phoenix_media::video::ffmpeg_available();
    if has_ffmpeg && !cancel.load(Ordering::Acquire) {
        run_stage2_subclip_bridge(lib, &pipeline, &videos, focus_videos, cancel, &mut summary);
        if !cancel.load(Ordering::Acquire) {
            // Stage 3: Direct Script↔Video alignment for remaining unmatched scripts into compilations.
            run_stage3_direct_align(lib, &pipeline, &videos, cancel, &mut summary);
        }
    }

    summary
}

fn score_1to1(script: &PoolScriptRow, script_parsed: &ParsedName, video: &VideoCandidate) -> f32 {
    let s_key = funscript::name_key(&script.original_name);
    let v_key = funscript::name_key(&video.name);
    if !s_key.is_empty() && s_key == v_key {
        return 1.0;
    }

    // Reject explicit part-number mismatch (e.g. `pt 1` vs `pt 2`).
    if !normalize::part_tokens_match(&script_parsed.part_tokens, &video.parsed.part_tokens) {
        return 0.0;
    }

    let tok_sim = normalize::token_set_similarity(&script_parsed.tokens, &video.parsed.tokens);
    let title_sim = if !script.title_norm.is_empty() && !video.parsed.title_norm.is_empty() {
        normalize::trigram_jaccard(&script.title_norm, &video.parsed.title_norm).max(
            normalize::normalized_edit_sim(&script.title_norm, &video.parsed.title_norm),
        )
    } else {
        0.0
    };
    let mut score = tok_sim.max(title_sim) * 0.65;

    // Creator / series folder & tag affinity.
    let creator_match = !script.creator_norm.is_empty()
        && (video.parsed.creator_norm == script.creator_norm
            || video.folder_names_lower.iter().any(|f| {
                f.contains(&script.creator_norm)
                    || normalize::normalized_edit_sim(f, &script.creator_norm) >= 0.8
            })
            || video.tags_lower.iter().any(|t| t == &script.creator_norm));
    if creator_match {
        score += 0.14;
    }

    let series_match = !script.series_norm.is_empty()
        && (video.parsed.series_norm == script.series_norm
            || video
                .folder_names_lower
                .iter()
                .any(|f| f.contains(&script.series_norm))
            || video.parsed.tokens.iter().any(|t| t == &script.series_norm));
    if series_match {
        score += 0.08;
    }

    // Date proximity.
    let date_close = match (script.date_ymd.as_deref(), video.parsed.date_ymd.as_deref()) {
        (Some(sd), Some(vd)) => normalize::date_distance_days(sd, vd).is_some_and(|d| d <= 3),
        _ => false,
    };
    if date_close {
        score += 0.12;
    }

    // Duration agreement (using either actual action duration or metadata.duration).
    let s_dur = script.metadata_duration_ms.unwrap_or(script.duration_ms);
    let v_dur = video.duration_ms;
    if s_dur > 0 && v_dur > 0 {
        let diff_actual = script.duration_ms.abs_diff(v_dur);
        let diff_meta = s_dur.abs_diff(v_dur);
        let best_diff = diff_actual.min(diff_meta);
        let rel = best_diff as f64 / v_dur.max(1) as f64;
        if best_diff <= 1_500 || rel <= 0.015 {
            score += 0.22;
            // Same-creator/folder date (±3 days) + exact duration (±1.5s) fallback for renamed titles!
            if date_close && (creator_match || series_match) {
                score = score.max(0.84);
            }
        } else if best_diff <= 3_500 || rel <= 0.025 {
            score += 0.15;
        } else if rel > 0.35 {
            // Very different duration -> unlikely to be a 1:1 match (may be a compilation segment).
            score *= 0.45;
        }
    }

    // Variant conflict penalty (EN vs JP, no_male_sounds, futa, censored/uncensored).
    let script_flags = normalize::parse_variant_flags(&script.variant_flags);
    score -= normalize::variant_conflict_penalty(&script_flags, &video.parsed.variant_flags);

    score.clamp(0.0, 1.0)
}

fn run_stage1_one_to_one(
    lib: &LiveLibrary,
    videos: &[VideoCandidate],
    cancel: &Arc<AtomicBool>,
    summary: &mut MatchPassSummary,
) {
    let unmatched = {
        let db = lib.aux();
        list_pool_scripts(db.conn(), Some(MAIN_AXIS), true).unwrap_or_default()
    };
    if unmatched.is_empty() {
        return;
    }

    let mut claimed_videos: HashSet<ItemId> = HashSet::new();
    for script in unmatched {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let script_parsed = normalize::parse_name(&script.original_name, None, None);
        let mut ranked: Vec<(&VideoCandidate, f32)> = videos
            .iter()
            .filter(|v| !claimed_videos.contains(&v.id))
            .map(|v| (v, score_1to1(&script, &script_parsed, v)))
            .filter(|&(_, sc)| sc >= 0.48)
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        let Some(&(best_vid, best_score)) = ranked.first() else {
            continue;
        };
        let second_score = ranked.get(1).map_or(0.0, |&(_, s)| s);
        let margin = best_score - second_score;

        // Never overwrite an existing manual choice or an existing main-axis sidecar!
        if video_has_manual_choice(lib, best_vid.id)
            || read_existing_sidecars(lib, best_vid.id, &best_vid.name).contains_key(MAIN_AXIS)
        {
            continue;
        }

        let s_dur = script.metadata_duration_ms.unwrap_or(script.duration_ms);
        let v_dur = best_vid.duration_ms;
        let ratio = if s_dur > 0 && v_dur > 0 {
            v_dur as f64 / s_dur as f64
        } else {
            1.0
        };
        let needs_trim_calibration = s_dur > 0
            && v_dur > 0
            && (s_dur.abs_diff(v_dur) > 3_500)
            && (0.65..=1.35).contains(&ratio);

        if best_score >= 0.78 && (margin >= 0.08 || best_score >= 0.99) && !needs_trim_calibration {
            if commit_1to1_match(lib, &script, best_vid.id, best_score >= 0.99) {
                claimed_videos.insert(best_vid.id);
                summary.matched_1to1 += 1;
            }
        } else if needs_trim_calibration && best_score >= 0.65 {
            // Try Stage 3 drift calibration if ffmpeg is available; otherwise queue for review.
            let pipeline = FfmpegVideoPipeline::new();
            let calibrated = if phoenix_media::video::ffmpeg_available()
                && let Some(sig) = get_or_extract_video_sig(
                    lib,
                    &pipeline,
                    best_vid.id,
                    best_vid.duration_ms,
                    cancel,
                )
                && let Some((_raw, parsed)) = pool::read_pool_script(lib.data_dir(), &script.hash)
                && let Some(res) = video_sig::calibrate_1to1_drift(
                    &script.speed_env,
                    &parsed.boundary_impulses(),
                    &sig,
                ) {
                if res.score >= 0.60 && res.margin >= 0.10 {
                    if let Some(cal) = recut::calibrate_1to1(
                        &parsed,
                        res.offset_ms,
                        res.rate,
                        best_vid.duration_ms,
                        &script.hash,
                        &script.original_name,
                    ) {
                        let json = cal.to_sidecar_json();
                        if pool::write_sidecar_for_item(lib, best_vid.id, MAIN_AXIS, &json).is_ok()
                        {
                            let _ = lib.set_funscript_pool_match(
                                &script.hash,
                                Some(best_vid.id),
                                Some("fuzzy"),
                            );
                            let _ = lib.delete_funscript_review_proposals_for_pool(&script.hash);
                            claimed_videos.insert(best_vid.id);
                            summary.matched_1to1 += 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    let _ = lib.upsert_funscript_review_proposal(
                        &script.hash,
                        best_vid.id,
                        "one_to_one",
                        res.offset_ms.max(0) as u64,
                        best_vid.duration_ms,
                        (-res.offset_ms).max(0) as u64,
                        script.duration_ms,
                        (res.rate * 1_000_000.0).round() as i64,
                        (res.score * 10_000.0).round() as i64,
                        (res.margin * 10_000.0).round() as i64,
                    );
                    summary.queued_reviews += 1;
                    true
                }
            } else {
                false
            };
            if !calibrated {
                let _ = lib.upsert_funscript_review_proposal(
                    &script.hash,
                    best_vid.id,
                    "one_to_one",
                    0,
                    best_vid.duration_ms.max(script.duration_ms),
                    0,
                    script.duration_ms,
                    (ratio * 1_000_000.0).round() as i64,
                    (best_score * 10_000.0).round() as i64,
                    (margin * 10_000.0).round() as i64,
                );
                summary.queued_reviews += 1;
            }
        } else if best_score >= 0.56 {
            let _ = lib.upsert_funscript_review_proposal(
                &script.hash,
                best_vid.id,
                "one_to_one",
                0,
                best_vid.duration_ms.max(script.duration_ms),
                0,
                script.duration_ms,
                1_000_000,
                (best_score * 10_000.0).round() as i64,
                (margin * 10_000.0).round() as i64,
            );
            summary.queued_reviews += 1;
        }
    }
}

fn commit_1to1_match(
    lib: &LiveLibrary,
    script: &PoolScriptRow,
    video_id: ItemId,
    is_exact: bool,
) -> bool {
    let Some((raw_bytes, _)) = pool::read_pool_script(lib.data_dir(), &script.hash) else {
        return false;
    };
    if pool::write_sidecar_for_item(lib, video_id, MAIN_AXIS, &raw_bytes).is_err() {
        return false;
    }
    let kind = if is_exact { "exact" } else { "fuzzy" };
    let _ = lib.set_funscript_pool_match(&script.hash, Some(video_id), Some(kind));
    let _ = lib.delete_funscript_review_proposals_for_pool(&script.hash);

    // Also copy multi-axis siblings from the same group!
    let siblings = {
        let db = lib.aux();
        list_pool_siblings_by_group(db.conn(), &script.group_key).unwrap_or_default()
    };
    for sib in siblings {
        if let Some((sib_bytes, _)) = pool::read_pool_script(lib.data_dir(), &sib.hash)
            && pool::write_sidecar_for_item(lib, video_id, &sib.axis, &sib_bytes).is_ok()
        {
            let _ = lib.set_funscript_pool_match(&sib.hash, Some(video_id), Some(kind));
        }
    }
    true
}

fn video_has_manual_choice(lib: &LiveLibrary, item_id: ItemId) -> bool {
    let db = lib.aux();
    get_link(db.conn(), item_id)
        .ok()
        .flatten()
        .is_some_and(|l| l.target.is_some())
}

/// Reads the resolved main (+ sibling axis) sidecar scripts currently sitting next to `video_id`.
fn read_existing_sidecars(
    lib: &LiveLibrary,
    video_id: ItemId,
    name: &str,
) -> BTreeMap<String, Funscript> {
    let mut out = BTreeMap::new();
    let original = lib.resolve_original_for_item(video_id);
    let stems = funscript::video_stems(
        Some(name),
        original
            .as_deref()
            .and_then(Path::file_stem)
            .and_then(|s| s.to_str()),
    );
    let mut dirs = lib.info_dirs_for_item(video_id);
    if let Some(parent) = original.as_deref().and_then(Path::parent)
        && !dirs.iter().any(|d| d == parent)
    {
        dirs.push(parent.to_path_buf());
    }
    for dir in dirs {
        let Ok(names) = funscript::sidecar_names(&dir) else {
            continue;
        };
        for cand in funscript::sidecar_candidates(&stems, &names, |n| dir.join(n)) {
            if out.contains_key(&cand.axis) {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&cand.location)
                && let Ok(parsed) = funscript::parse(&bytes)
            {
                out.insert(cand.axis, parsed);
            }
        }
    }
    out
}

fn get_or_extract_video_sig(
    lib: &LiveLibrary,
    pipeline: &FfmpegVideoPipeline,
    item_id: ItemId,
    duration_ms: u64,
    cancel: &Arc<AtomicBool>,
) -> Option<VideoSignature> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let path = lib.resolve_original_for_item(item_id)?;
    let meta = std::fs::metadata(&path).ok()?;
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));

    {
        let db = lib.aux();
        if let Ok(Some(cached)) = get_video_sig(db.conn(), item_id)
            && cached.file_size == size
            && cached.file_mtime_ns == mtime_ns
        {
            return Some(VideoSignature {
                duration_ms: cached.duration_ms,
                dhash_2fps: video_sig::unpack_dhashes(&cached.dhash_2fps),
                cuts_10fps: cached.cuts_10fps,
                motion_10fps: cached.motion_10fps,
                audio_20hz: cached.audio_20hz,
            });
        }
    }

    let sig =
        video_sig::extract_video_signature(pipeline, &path, duration_ms, true, cancel).ok()?;
    let row = VideoSigRow {
        item_id,
        file_size: size,
        file_mtime_ns: mtime_ns,
        duration_ms: sig.duration_ms,
        dhash_2fps: video_sig::pack_dhashes(&sig.dhash_2fps),
        cuts_10fps: sig.cuts_10fps.clone(),
        motion_10fps: sig.motion_10fps.clone(),
        audio_20hz: sig.audio_20hz.clone(),
        updated_at_ms: now_ms(),
    };
    let _ = lib.upsert_funscript_video_sig(&row);
    Some(sig)
}

fn shares_scope(a: &VideoCandidate, b: &VideoCandidate) -> bool {
    if !a.parsed.creator_norm.is_empty() && a.parsed.creator_norm == b.parsed.creator_norm {
        return true;
    }
    if !a.parsed.series_norm.is_empty() && a.parsed.series_norm == b.parsed.series_norm {
        return true;
    }
    if a.folder_names_lower
        .iter()
        .any(|f| !f.is_empty() && b.folder_names_lower.contains(f))
    {
        return true;
    }
    false
}

/// Stage 2: Video↔Video Sub-Clip Containment (`V_single ⊂ V_comp`) for bidirectional stitch & split.
fn run_stage2_subclip_bridge(
    lib: &LiveLibrary,
    pipeline: &FfmpegVideoPipeline,
    videos: &[VideoCandidate],
    focus_videos: &[ItemId],
    cancel: &Arc<AtomicBool>,
    summary: &mut MatchPassSummary,
) {
    // Identify compilation candidates: videos at least 2x longer than another same-scope video
    // (or explicitly tagged as compilation) with duration >= 20s.
    let comps: Vec<&VideoCandidate> = videos
        .iter()
        .filter(|v| {
            v.duration_ms >= 20_000
                && (v.parsed.variant_flags.contains("compilation")
                    || videos.iter().any(|s| {
                        s.id != v.id
                            && s.duration_ms >= 4_000
                            && v.duration_ms >= s.duration_ms.saturating_mul(2)
                            && shares_scope(s, v)
                    }))
        })
        .collect();
    if comps.is_empty() {
        return;
    }

    for comp in comps {
        let singles: Vec<&VideoCandidate> = videos
            .iter()
            .filter(|s| {
                s.id != comp.id
                    && s.duration_ms >= 4_000
                    && s.duration_ms * 10 <= comp.duration_ms * 9
                    && shares_scope(s, comp)
                    && (focus_videos.is_empty()
                        || focus_videos.contains(&comp.id)
                        || focus_videos.contains(&s.id))
            })
            .collect();
        if singles.is_empty() {
            continue;
        }

        let comp_sidecars = read_existing_sidecars(lib, comp.id, &comp.name);
        let comp_has_non_stitched = comp_sidecars.get(MAIN_AXIS).is_some_and(|s| {
            s.metadata
                .suzaku
                .as_ref()
                .is_none_or(|p| p.kind != "stitched")
        });

        // Only pay ffmpeg extraction cost if at least one direction has a script to transfer!
        let mut single_sidecars_map: HashMap<ItemId, BTreeMap<String, Funscript>> = HashMap::new();
        for s in &singles {
            let sc = read_existing_sidecars(lib, s.id, &s.name);
            if !sc.is_empty() {
                single_sidecars_map.insert(s.id, sc);
            }
        }
        let can_forward = !comp_has_non_stitched && !single_sidecars_map.is_empty();
        let can_reverse = comp_sidecars.contains_key(MAIN_AXIS)
            && singles.iter().any(|s| {
                !single_sidecars_map.contains_key(&s.id) && !video_has_manual_choice(lib, s.id)
            });
        if !can_forward && !can_reverse {
            continue;
        }

        let Some(comp_sig) =
            get_or_extract_video_sig(lib, pipeline, comp.id, comp.duration_ms, cancel)
        else {
            continue;
        };

        let mut forward_main_sources: Vec<StitchSource> = Vec::new();
        let mut forward_axis_sources: BTreeMap<String, Vec<StitchSource>> = BTreeMap::new();

        for single in &singles {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let Some(single_sig) =
                get_or_extract_video_sig(lib, pipeline, single.id, single.duration_ms, cancel)
            else {
                continue;
            };
            let Some(m) = video_sig::find_subclip_in_compilation(&single_sig, &comp_sig) else {
                continue;
            };

            // Forward Stitch: Single -> Compilation
            if can_forward
                && let Some(sc_map) = single_sidecars_map.get(&single.id)
                && let Some(main_script) = sc_map.get(MAIN_AXIS)
            {
                let source_hash = find_pool_hash_for_item(lib, single.id)
                    .unwrap_or_else(|| format!("item:{}", single.id.0));
                forward_main_sources.push(StitchSource {
                    script: main_script.clone(),
                    comp_start_ms: m.comp_start_ms,
                    comp_end_ms: m.comp_end_ms,
                    clip_in_ms: m.clip_in_ms,
                    clip_out_ms: m.clip_out_ms,
                    rate: 1.0,
                    source_hash: source_hash.clone(),
                    source_name: single.name.clone(),
                });
                for (axis, ax_script) in sc_map {
                    if axis != MAIN_AXIS {
                        forward_axis_sources
                            .entry(axis.clone())
                            .or_default()
                            .push(StitchSource {
                                script: ax_script.clone(),
                                comp_start_ms: m.comp_start_ms,
                                comp_end_ms: m.comp_end_ms,
                                clip_in_ms: m.clip_in_ms,
                                clip_out_ms: m.clip_out_ms,
                                rate: 1.0,
                                source_hash: source_hash.clone(),
                                source_name: single.name.clone(),
                            });
                    }
                }
            }

            // Reverse Split: Compilation -> Single
            if can_reverse
                && !single_sidecars_map.contains_key(&single.id)
                && !video_has_manual_choice(lib, single.id)
                && let Some(comp_main) = comp_sidecars.get(MAIN_AXIS)
            {
                let comp_hash = find_pool_hash_for_item(lib, comp.id)
                    .unwrap_or_else(|| format!("item:{}", comp.id.0));
                if let Some(sliced) = recut::slice_single(
                    comp_main,
                    m.comp_start_ms,
                    m.comp_end_ms,
                    m.clip_in_ms,
                    1.0,
                    &comp_hash,
                    &comp.name,
                    Some(single.name.clone()),
                ) {
                    let json = sliced.to_sidecar_json();
                    if pool::write_sidecar_for_item(lib, single.id, MAIN_AXIS, &json).is_ok() {
                        summary.sliced_singles += 1;
                        // Also slice matching sibling axes!
                        for (axis, comp_ax) in &comp_sidecars {
                            if axis == MAIN_AXIS {
                                continue;
                            }
                            if let Some(ax_sliced) = recut::slice_single(
                                comp_ax,
                                m.comp_start_ms,
                                m.comp_end_ms,
                                m.clip_in_ms,
                                1.0,
                                &comp_hash,
                                &comp.name,
                                Some(single.name.clone()),
                            ) {
                                let _ = pool::write_sidecar_for_item(
                                    lib,
                                    single.id,
                                    axis,
                                    &ax_sliced.to_sidecar_json(),
                                );
                            }
                        }
                    }
                }
            }
        }

        if !forward_main_sources.is_empty()
            && write_or_merge_stitched_comp(
                lib,
                comp,
                &comp_sidecars,
                forward_main_sources,
                forward_axis_sources,
            )
        {
            summary.stitched_comps += 1;
        }
    }
}

fn find_pool_hash_for_item(lib: &LiveLibrary, item_id: ItemId) -> Option<String> {
    let db = lib.aux();
    db.conn()
        .query_row(
            "SELECT hash FROM funscript_pool WHERE matched_item_id = ?1 AND axis = 'main' LIMIT 1",
            [item_id.0],
            |r| r.get(0),
        )
        .ok()
}

fn load_segment_script_for_axis(lib: &LiveLibrary, hash: &str, axis: &str) -> Option<Funscript> {
    if axis == MAIN_AXIS {
        if let Some((_, s)) = pool::read_pool_script(lib.data_dir(), hash) {
            return Some(s);
        }
    } else if phoenix_db::funscript::is_valid_pool_hash(hash) {
        // Resolve the sibling axis pool entry sharing the same group_key as `hash`, or check
        // the matched single video's sibling sidecar.
        let (group_key, matched_item) = {
            let db = lib.aux();
            get_pool_script(db.conn(), hash)
                .ok()
                .flatten()
                .map(|r| (r.group_key, r.matched_item_id))
                .unwrap_or_default()
        };
        if !group_key.is_empty() {
            let siblings = {
                let db = lib.aux();
                list_pool_siblings_by_group(db.conn(), &group_key).unwrap_or_default()
            };
            if let Some(sib) = siblings.into_iter().find(|s| s.axis == axis)
                && let Some((_, s)) = pool::read_pool_script(lib.data_dir(), &sib.hash)
            {
                return Some(s);
            }
        }
        if let Some(sid) = matched_item {
            let orig = lib.resolve_original_for_item(sid);
            let stem = orig
                .as_deref()
                .and_then(Path::file_stem)
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if let Some(s) = read_existing_sidecars(lib, sid, stem).remove(axis) {
                return Some(s);
            }
        }
    }
    if let Some(raw_id) = hash
        .strip_prefix("item:")
        .and_then(|s| s.parse::<u32>().ok())
    {
        let sid = ItemId(raw_id);
        let orig = lib.resolve_original_for_item(sid);
        let stem = orig
            .as_deref()
            .and_then(Path::file_stem)
            .and_then(|s| s.to_str())
            .unwrap_or("");
        return read_existing_sidecars(lib, sid, stem).remove(axis);
    }
    None
}

fn write_or_merge_stitched_comp(
    lib: &LiveLibrary,
    comp: &VideoCandidate,
    existing_comp_sidecars: &BTreeMap<String, Funscript>,
    incoming_main: Vec<StitchSource>,
    incoming_axes: BTreeMap<String, Vec<StitchSource>>,
) -> bool {
    let existing_segments: &[SuzakuSegment] = existing_comp_sidecars
        .get(MAIN_AXIS)
        .and_then(|s| s.metadata.suzaku.as_ref())
        .filter(|p| p.kind == "stitched")
        .map(|p| p.segments.as_slice())
        .unwrap_or(&[]);

    let merged_main = recut::merge_stitched_sources(existing_segments, incoming_main, |hash| {
        load_segment_script_for_axis(lib, hash, MAIN_AXIS)
    });

    let main_unchanged = existing_segments.len() == merged_main.len()
        && existing_segments
            .iter()
            .zip(merged_main.iter())
            .all(|(a, b)| {
                a.start_ms == b.comp_start_ms
                    && a.end_ms == b.comp_end_ms
                    && a.source_hash == b.source_hash
            });

    let mut wrote_any = false;
    if !main_unchanged {
        let Some(stitched) =
            recut::stitch_compilation(&merged_main, comp.duration_ms, Some(comp.name.clone()))
        else {
            return false;
        };
        let json = stitched.to_sidecar_json();
        if pool::write_sidecar_for_item(lib, comp.id, MAIN_AXIS, &json).is_err() {
            return false;
        }
        wrote_any = true;
        for src in &merged_main {
            if phoenix_db::funscript::is_valid_pool_hash(&src.source_hash) {
                // Never overwrite `matched_item_id` on a pool script already matched 1:1 to a single clip!
                let already_matched = {
                    let db = lib.aux();
                    get_pool_script(db.conn(), &src.source_hash)
                        .ok()
                        .flatten()
                        .is_some_and(|r| r.matched_item_id.is_some())
                };
                if !already_matched {
                    let _ = lib.set_funscript_pool_match(
                        &src.source_hash,
                        Some(comp.id),
                        Some("stitched"),
                    );
                }
                let _ = lib.delete_funscript_review_proposals_for_pool(&src.source_hash);
            }
        }
    }

    // Merge existing stitched segments per sibling axis so earlier sibling segments are preserved!
    for (axis, ax_sources) in incoming_axes {
        let existing_ax_segs: &[SuzakuSegment] = existing_comp_sidecars
            .get(&axis)
            .and_then(|s| s.metadata.suzaku.as_ref())
            .filter(|p| p.kind == "stitched")
            .map(|p| p.segments.as_slice())
            .unwrap_or(&[]);
        let merged_ax = recut::merge_stitched_sources(existing_ax_segs, ax_sources, |hash| {
            load_segment_script_for_axis(lib, hash, &axis)
        });
        let ax_unchanged = existing_ax_segs.len() == merged_ax.len()
            && existing_ax_segs.iter().zip(merged_ax.iter()).all(|(a, b)| {
                a.start_ms == b.comp_start_ms
                    && a.end_ms == b.comp_end_ms
                    && a.source_hash == b.source_hash
            });
        if !ax_unchanged
            && let Some(ax_stitched) =
                recut::stitch_compilation(&merged_ax, comp.duration_ms, Some(comp.name.clone()))
            && pool::write_sidecar_for_item(lib, comp.id, &axis, &ax_stitched.to_sidecar_json())
                .is_ok()
        {
            wrote_any = true;
        }
    }
    wrote_any
}

/// Stage 3: Direct Script↔Video Alignment when only one video side exists.
fn run_stage3_direct_align(
    lib: &LiveLibrary,
    pipeline: &FfmpegVideoPipeline,
    videos: &[VideoCandidate],
    cancel: &Arc<AtomicBool>,
    summary: &mut MatchPassSummary,
) {
    let unmatched = {
        let db = lib.aux();
        list_pool_scripts(db.conn(), Some(MAIN_AXIS), true).unwrap_or_default()
    };
    if unmatched.is_empty() {
        return;
    }

    for comp in videos {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        if comp.duration_ms < 30_000 {
            continue;
        }
        let scoped_scripts: Vec<&PoolScriptRow> = unmatched
            .iter()
            .filter(|s| {
                s.duration_ms >= 5_000
                    && s.duration_ms * 10 <= comp.duration_ms * 9
                    && script_shares_scope(s, comp)
            })
            .collect();
        if scoped_scripts.is_empty() {
            continue;
        }
        let comp_sidecars = read_existing_sidecars(lib, comp.id, &comp.name);
        if comp_sidecars.get(MAIN_AXIS).is_some_and(|s| {
            s.metadata
                .suzaku
                .as_ref()
                .is_none_or(|p| p.kind != "stitched")
        }) {
            continue;
        }
        let Some(comp_sig) =
            get_or_extract_video_sig(lib, pipeline, comp.id, comp.duration_ms, cancel)
        else {
            continue;
        };

        struct AlignedCand<'a> {
            pool: &'a PoolScriptRow,
            script: Funscript,
            start_ms: u64,
            end_ms: u64,
            score: f32,
            margin: f32,
        }

        let mut high_cands: Vec<AlignedCand<'_>> = Vec::new();
        for ps in scoped_scripts {
            let Some((_, parsed)) = pool::read_pool_script(lib.data_dir(), &ps.hash) else {
                continue;
            };
            let bounds = parsed.boundary_impulses();
            let Some(res) = video_sig::align_script_to_video(&ps.speed_env, &bounds, &comp_sig)
            else {
                continue;
            };
            let start_ms = res.offset_ms.max(0) as u64;
            let end_ms = start_ms
                .saturating_add(ps.duration_ms)
                .min(comp.duration_ms);
            if end_ms <= start_ms {
                continue;
            }
            if res.score >= 0.62 && res.margin >= 0.12 {
                high_cands.push(AlignedCand {
                    pool: ps,
                    script: parsed,
                    start_ms,
                    end_ms,
                    score: res.score,
                    margin: res.margin,
                });
            } else if res.score >= 0.42 && res.margin >= 0.05 {
                let _ = lib.upsert_funscript_review_proposal(
                    &ps.hash,
                    comp.id,
                    "stitch_segment",
                    start_ms,
                    end_ms,
                    0,
                    ps.duration_ms,
                    1_000_000,
                    (res.score * 10_000.0).round() as i64,
                    (res.margin * 10_000.0).round() as i64,
                );
                summary.queued_reviews += 1;
            }
        }

        if high_cands.is_empty() {
            continue;
        }
        let intervals: Vec<WeightedInterval> = high_cands
            .iter()
            .enumerate()
            .map(|(idx, c)| WeightedInterval {
                index: idx,
                start_ms: c.start_ms,
                end_ms: c.end_ms,
                weight: f64::from(c.score) + f64::from(c.margin) * 0.5,
            })
            .collect();
        let chosen = recut::select_non_overlapping(&intervals, 0);
        let sources: Vec<StitchSource> = chosen
            .into_iter()
            .map(|idx| {
                let c = &high_cands[idx];
                StitchSource {
                    script: c.script.clone(),
                    comp_start_ms: c.start_ms,
                    comp_end_ms: c.end_ms,
                    clip_in_ms: 0,
                    clip_out_ms: c.pool.duration_ms,
                    rate: 1.0,
                    source_hash: c.pool.hash.clone(),
                    source_name: c.pool.original_name.clone(),
                }
            })
            .collect();
        if write_or_merge_stitched_comp(lib, comp, &comp_sidecars, sources, BTreeMap::new()) {
            summary.stitched_comps += 1;
        }
    }
}

fn script_shares_scope(script: &PoolScriptRow, video: &VideoCandidate) -> bool {
    if !script.creator_norm.is_empty()
        && (video.parsed.creator_norm == script.creator_norm
            || video
                .folder_names_lower
                .iter()
                .any(|f| f.contains(&script.creator_norm))
            || video.tags_lower.iter().any(|t| t == &script.creator_norm))
    {
        return true;
    }
    if !script.series_norm.is_empty()
        && (video.parsed.series_norm == script.series_norm
            || video
                .folder_names_lower
                .iter()
                .any(|f| f.contains(&script.series_norm)))
    {
        return true;
    }
    false
}

/// Applies one queued review proposal (`one_to_one`, `stitch_segment`, or `split_clip`) and
/// removes it from `funscript_review_queue`.
pub fn apply_review_proposal(lib: &LiveLibrary, proposal_id: i64) -> phoenix_core::Result<()> {
    let Some(prop) = lib.get_funscript_review_proposal(proposal_id)? else {
        return Ok(());
    };
    let Some((raw_bytes, parsed)) = pool::read_pool_script(lib.data_dir(), &prop.pool_hash) else {
        lib.delete_funscript_review_proposal(proposal_id)?;
        return Ok(());
    };
    let rate = (prop.rate_ppm as f64 / 1_000_000.0).clamp(0.5, 2.0);
    let video_dur: u64 = {
        let db = lib.aux();
        db.conn()
            .query_row(
                "SELECT duration_ms FROM items WHERE id = ?1",
                [prop.video_item_id.0],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
            .unwrap_or(0)
            .max(0) as u64
    };

    match prop.proposal_kind.as_str() {
        "stitch_segment" => {
            let existing = read_existing_sidecars(lib, prop.video_item_id, &prop.video_name);
            let comp = VideoCandidate {
                id: prop.video_item_id,
                name: prop.video_name.clone(),
                duration_ms: video_dur.max(prop.video_end_ms),
                folder_names_lower: Vec::new(),
                tags_lower: Vec::new(),
                parsed: ParsedName::default(),
            };
            let source = StitchSource {
                script: parsed,
                comp_start_ms: prop.video_start_ms,
                comp_end_ms: prop.video_end_ms,
                clip_in_ms: prop.script_in_ms,
                clip_out_ms: prop.script_out_ms,
                rate,
                source_hash: prop.pool_hash.clone(),
                source_name: prop.pool_name.clone(),
            };
            write_or_merge_stitched_comp(lib, &comp, &existing, vec![source], BTreeMap::new());
        }
        "split_clip" => {
            if let Some(sliced) = recut::slice_single(
                &parsed,
                prop.script_in_ms,
                prop.script_out_ms,
                prop.video_start_ms,
                rate,
                &prop.pool_hash,
                &prop.pool_name,
                Some(prop.video_name.clone()),
            ) {
                pool::write_sidecar_for_item(
                    lib,
                    prop.video_item_id,
                    MAIN_AXIS,
                    &sliced.to_sidecar_json(),
                )?;
            }
        }
        _ => {
            // `one_to_one`
            let bytes =
                if prop.video_start_ms > 0 || prop.script_in_ms > 0 || (rate - 1.0).abs() > 0.005 {
                    let offset = prop.video_start_ms as i64 - prop.script_in_ms as i64;
                    recut::calibrate_1to1(
                        &parsed,
                        offset,
                        rate,
                        video_dur.max(prop.video_end_ms),
                        &prop.pool_hash,
                        &prop.pool_name,
                    )
                    .map(|s| s.to_sidecar_json())
                    .unwrap_or(raw_bytes)
                } else {
                    raw_bytes
                };
            pool::write_sidecar_for_item(lib, prop.video_item_id, MAIN_AXIS, &bytes)?;
            let _ = lib.set_funscript_pool_match(
                &prop.pool_hash,
                Some(prop.video_item_id),
                Some("manual"),
            );
            // Also write multi-axis siblings from the same group if present.
            let group_key = {
                let db = lib.aux();
                get_pool_script(db.conn(), &prop.pool_hash)
                    .ok()
                    .flatten()
                    .map(|p| p.group_key)
                    .unwrap_or_default()
            };
            if !group_key.is_empty() {
                let siblings = {
                    let db = lib.aux();
                    list_pool_siblings_by_group(db.conn(), &group_key).unwrap_or_default()
                };
                for sib in siblings {
                    if let Some((sib_bytes, _)) = pool::read_pool_script(lib.data_dir(), &sib.hash)
                    {
                        let _ = pool::write_sidecar_for_item(
                            lib,
                            prop.video_item_id,
                            &sib.axis,
                            &sib_bytes,
                        );
                    }
                }
            }
        }
    }
    lib.delete_funscript_review_proposal(proposal_id)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::seeded_library;

    const SAMPLE: &[u8] =
        br#"{"version":"1.0","actions":[{"at":0,"pos":10},{"at":1000,"pos":90},{"at":96000,"pos":10}]}"#;

    #[test]
    fn stage1_matches_renamed_video_via_folder_date_and_exact_duration_and_writes_colocated_sidecar()
     {
        let (lib, dir) = seeded_library("fs-automatch-stage1");
        let vid_info = lib.uploads_dir().join("VIDDATE000001.info");
        std::fs::create_dir_all(&vid_info).unwrap();
        std::fs::write(vid_info.join("2025-7-1 - Chizuru's Thanks.mp4"), b"mp4").unwrap();
        lib.mark_uploads_present();

        lib.exec_sql_for_test(
            "INSERT INTO folders (id, name, sort_order, modified_at_ms)
               VALUES (90, 'Totonito', 0, 1);
             INSERT INTO items (id, eagle_id, name, ext, kind, duration_ms, created_at_ms, modified_at_ms)
               VALUES (900, 'VIDDATE000001', '2025-7-1 - Chizuru''s Thanks', 'mp4', 'video', 96080, 1, 1);
             INSERT INTO item_folders (item_id, folder_id, position) VALUES (900, 90, 0);",
        );

        let (hash, added) = pool::ingest_script_bytes(
            &lib,
            "[Totonito] [2025-07-02] Finally Moved Forward",
            "grp-chizuru",
            SAMPLE,
        )
        .unwrap();
        assert!(added);

        let mut summary = MatchPassSummary::default();
        let videos = load_video_candidates(&lib, &[]);
        let cancel = Arc::new(AtomicBool::new(false));
        run_stage1_one_to_one(&lib, &videos, &cancel, &mut summary);
        assert_eq!(summary.matched_1to1, 1);

        let sidecar = vid_info.join("2025-7-1 - Chizuru's Thanks.funscript");
        assert!(sidecar.is_file(), "sidecar written directly next to video");

        let db = lib.aux();
        let row = get_pool_script(db.conn(), &hash).unwrap().unwrap();
        assert_eq!(row.matched_item_id, Some(ItemId(900)));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stage1_skips_video_that_already_has_main_sidecar() {
        let (lib, dir) = seeded_library("fs-automatch-skip-existing");
        let vid_info = lib.uploads_dir().join("VIDEXIST00001.info");
        std::fs::create_dir_all(&vid_info).unwrap();
        std::fs::write(vid_info.join("Alya Beach.mp4"), b"mp4").unwrap();
        let original_sidecar =
            br#"{"version":"1.0","actions":[{"at":0,"pos":42},{"at":5000,"pos":42}]}"#;
        std::fs::write(vid_info.join("Alya Beach.funscript"), original_sidecar).unwrap();
        lib.mark_uploads_present();

        lib.exec_sql_for_test(
            "INSERT INTO items (id, eagle_id, name, ext, kind, duration_ms, created_at_ms, modified_at_ms)
               VALUES (910, 'VIDEXIST00001', 'Alya Beach', 'mp4', 'video', 96000, 1, 1);",
        );

        let (hash, _) = pool::ingest_script_bytes(&lib, "Alya Beach", "grp-alya", SAMPLE).unwrap();
        let mut summary = MatchPassSummary::default();
        let videos = load_video_candidates(&lib, &[]);
        let cancel = Arc::new(AtomicBool::new(false));
        run_stage1_one_to_one(&lib, &videos, &cancel, &mut summary);
        assert_eq!(summary.matched_1to1, 0);

        let on_disk = std::fs::read(vid_info.join("Alya Beach.funscript")).unwrap();
        assert_eq!(
            on_disk, original_sidecar,
            "existing main sidecar must not be overwritten"
        );
        let row = get_pool_script(lib.aux().conn(), &hash).unwrap().unwrap();
        assert_eq!(row.matched_item_id, None);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stitched_comp_merges_sibling_axes_and_preserves_single_matched_item_id() {
        let (lib, dir) = seeded_library("fs-stitch-merge-axes");
        let comp_info = lib.uploads_dir().join("COMPVID000001.info");
        std::fs::create_dir_all(&comp_info).unwrap();
        std::fs::write(comp_info.join("Compilation.mp4"), b"mp4").unwrap();
        lib.mark_uploads_present();

        lib.exec_sql_for_test(
            "INSERT INTO items (id, eagle_id, name, ext, kind, duration_ms, created_at_ms, modified_at_ms)
               VALUES (920, 'COMPVID000001', 'Compilation', 'mp4', 'video', 120000, 1, 1);
             INSERT INTO items (id, eagle_id, name, ext, kind, duration_ms, created_at_ms, modified_at_ms)
               VALUES (921, 'SINGVID000001', 'SingleOne', 'mp4', 'video', 30000, 1, 1);",
        );

        let main_1 = br#"{"version":"1.0","actions":[{"at":0,"pos":10},{"at":10000,"pos":90}]}"#;
        let roll_1 = br#"{"version":"1.0","actions":[{"at":0,"pos":25},{"at":10000,"pos":75}]}"#;
        let main_2 = br#"{"version":"1.0","actions":[{"at":0,"pos":20},{"at":10000,"pos":80}]}"#;
        let roll_2 = br#"{"version":"1.0","actions":[{"at":0,"pos":30},{"at":10000,"pos":70}]}"#;

        let (h1, _) = pool::ingest_script_bytes(&lib, "SingleOne", "grp-s1", main_1).unwrap();
        let _ = pool::ingest_script_bytes(&lib, "SingleOne.roll", "grp-s1", roll_1).unwrap();
        let (h2, _) = pool::ingest_script_bytes(&lib, "SingleTwo", "grp-s2", main_2).unwrap();
        let _ = pool::ingest_script_bytes(&lib, "SingleTwo.roll", "grp-s2", roll_2).unwrap();

        // SingleOne is ALREADY matched 1:1 to single video 921; stitching it into comp 920 must NOT clobber 921.
        lib.set_funscript_pool_match(&h1, Some(ItemId(921)), Some("exact"))
            .unwrap();

        let comp = VideoCandidate {
            id: ItemId(920),
            name: "Compilation".into(),
            duration_ms: 120_000,
            folder_names_lower: Vec::new(),
            tags_lower: Vec::new(),
            parsed: ParsedName::default(),
        };

        // Pass 1: stitch segment 1 (main + roll).
        let mut axes1 = BTreeMap::new();
        axes1.insert(
            "roll".to_string(),
            vec![StitchSource {
                script: phoenix_media::funscript::parse(roll_1).unwrap(),
                comp_start_ms: 0,
                comp_end_ms: 10_000,
                clip_in_ms: 0,
                clip_out_ms: 10_000,
                rate: 1.0,
                source_hash: h1.clone(),
                source_name: "SingleOne".into(),
            }],
        );
        assert!(write_or_merge_stitched_comp(
            &lib,
            &comp,
            &BTreeMap::new(),
            vec![StitchSource {
                script: phoenix_media::funscript::parse(main_1).unwrap(),
                comp_start_ms: 0,
                comp_end_ms: 10_000,
                clip_in_ms: 0,
                clip_out_ms: 10_000,
                rate: 1.0,
                source_hash: h1.clone(),
                source_name: "SingleOne".into(),
            }],
            axes1,
        ));

        // Verify single 921 match was NOT clobbered to comp 920.
        let r1 = get_pool_script(lib.aux().conn(), &h1).unwrap().unwrap();
        assert_eq!(r1.matched_item_id, Some(ItemId(921)));

        // Pass 2: later, segment 2 arrives (main + roll). Existing roll segment 1 MUST be preserved!
        let existing = read_existing_sidecars(&lib, comp.id, &comp.name);
        assert!(existing.contains_key("roll"));
        let mut axes2 = BTreeMap::new();
        axes2.insert(
            "roll".to_string(),
            vec![StitchSource {
                script: phoenix_media::funscript::parse(roll_2).unwrap(),
                comp_start_ms: 20_000,
                comp_end_ms: 30_000,
                clip_in_ms: 0,
                clip_out_ms: 10_000,
                rate: 1.0,
                source_hash: h2.clone(),
                source_name: "SingleTwo".into(),
            }],
        );
        assert!(write_or_merge_stitched_comp(
            &lib,
            &comp,
            &existing,
            vec![StitchSource {
                script: phoenix_media::funscript::parse(main_2).unwrap(),
                comp_start_ms: 20_000,
                comp_end_ms: 30_000,
                clip_in_ms: 0,
                clip_out_ms: 10_000,
                rate: 1.0,
                source_hash: h2.clone(),
                source_name: "SingleTwo".into(),
            }],
            axes2,
        ));

        // Segment 2 had matched_item_id == None, so it gets linked to comp 920.
        let r2 = get_pool_script(lib.aux().conn(), &h2).unwrap().unwrap();
        assert_eq!(r2.matched_item_id, Some(ItemId(920)));
        // Segment 1 STILL points to single 921.
        let r1_after = get_pool_script(lib.aux().conn(), &h1).unwrap().unwrap();
        assert_eq!(r1_after.matched_item_id, Some(ItemId(921)));

        // Both main and roll sidecars now contain 2 merged stitched segments.
        let merged = read_existing_sidecars(&lib, comp.id, &comp.name);
        let main_segs = &merged[MAIN_AXIS].metadata.suzaku.as_ref().unwrap().segments;
        let roll_segs = &merged["roll"].metadata.suzaku.as_ref().unwrap().segments;
        assert_eq!(main_segs.len(), 2);
        assert_eq!(
            roll_segs.len(),
            2,
            "previous roll segment must be preserved when merging new stitched segment"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn locked_vault_folder_fails_closed_in_match_pass_and_clears_snapshot_on_relock() {
        let (lib, dir) = seeded_library("fs-vault-lock-isolation");
        let vid_info = lib.uploads_dir().join("VAULTVID00001.info");
        std::fs::create_dir_all(&vid_info).unwrap();
        std::fs::write(vid_info.join("Secret Clip.mp4"), b"mp4").unwrap();
        lib.mark_uploads_present();

        lib.exec_sql_for_test(
            "INSERT INTO folders (id, name, eagle_extra_json, sort_order, modified_at_ms)
               VALUES (88, 'Vault', '{\"password\":\"secret\"}', 0, 1);
             INSERT INTO items (id, eagle_id, name, ext, kind, duration_ms, created_at_ms, modified_at_ms)
               VALUES (930, 'VAULTVID00001', 'Secret Clip', 'mp4', 'video', 96000, 1, 1);
             INSERT INTO item_folders (item_id, folder_id, position) VALUES (930, 88, 0);",
        );
        let _ = pool::ingest_script_bytes(&lib, "Secret Clip", "grp-secret", SAMPLE).unwrap();

        // Fail-closed: before any UI unlock, `effective_locked_folder_ids` includes folder 88.
        let locked = lib.effective_locked_folder_ids().unwrap();
        assert!(locked.contains(&FolderId(88)));

        let summary = run_match_pass(&lib, &[], &locked);
        assert_eq!(summary.matched_1to1, 0);
        assert!(
            !vid_info.join("Secret Clip.funscript").exists(),
            "locked vault video must never receive sidecar from background scan"
        );

        // Unlocking removes folder 88 from effective locked set; re-locking clears cached state.
        let mut unlocked = std::collections::HashSet::new();
        unlocked.insert(FolderId(88));
        lib.set_exif_unlocked_folders(&unlocked);
        assert!(lib.effective_locked_folder_ids().unwrap().is_empty());

        clear_cached_state();
        let snap = snapshot();
        assert!(snap.reviews.is_empty());
        assert_eq!(snap.stats.total_scripts, 0);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clear_cached_state_epoch_bump_discards_stale_scan_and_stats_publishes() {
        let (lib, dir) = seeded_library("fs-epoch-race");
        let lib = Arc::new(lib);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut c = Coordinator {
            snapshot: AutoMatchSnapshot {
                running: true,
                status_line: "Scanning…".into(),
                stats: PoolStats::default(),
                reviews: Vec::new(),
            },
            queued_rerun: false,
            pending_focus: Vec::new(),
            pending_lib: None,
            pending_wake: None,
            active_db_path: Some(lib.db_path.clone()),
            allow_writes: true,
            snapshot_epoch: 10,
            stats_refresh_in_flight: true,
            last_stats_key: Some((lib.db_path.clone(), vec![], 10)),
            cancel: Arc::clone(&cancel),
        };

        let stale_stats = PoolStats {
            total_scripts: 9,
            matched_scripts: 4,
            stitched_scripts: 1,
            review_count: 2,
        };
        let stale_reviews = vec![ReviewProposal {
            id: 1,
            pool_hash: "a".repeat(64),
            pool_name: "Secret".into(),
            video_item_id: ItemId(1),
            video_name: "SecretVid".into(),
            proposal_kind: "one_to_one".into(),
            video_start_ms: 0,
            video_end_ms: 1000,
            script_in_ms: 0,
            script_out_ms: 1000,
            rate_ppm: 1_000_000,
            score_bps: 8000,
            margin_bps: 2000,
            created_at_ms: 1,
        }];

        // Simulate `clear_cached_state()` (folder re-lock / App Lock) bumping epoch from 10 -> 11
        // AFTER the worker captured `post_epoch = 10` and queried stats/reviews.
        c.snapshot_epoch = 11;

        let next = finish_scan_iteration(
            &mut c,
            &lib,
            &None,
            &cancel,
            ScanIterationOutcome {
                start_epoch: 10,
                post_epoch: 10,
                publish_payload: Some((stale_stats, stale_reviews.clone())),
                status_line: "Last scan: 4 matched".into(),
            },
        );
        assert!(next.is_none());
        assert!(!c.snapshot.running);
        assert_eq!(c.snapshot.stats.total_scripts, 0);
        assert!(c.snapshot.reviews.is_empty());
        assert!(c.last_stats_key.is_none());

        // Same guard on async `request_stats_refresh` completion: stale epoch 10 must be dropped.
        let published =
            publish_stats_refresh_outcome(&mut c, &lib.db_path, 10, stale_stats, stale_reviews);
        assert!(!published);
        assert!(!c.stats_refresh_in_flight);
        assert_eq!(c.snapshot.stats.total_scripts, 0);
        assert!(c.snapshot.reviews.is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn library_switch_cancels_old_scan_and_switches_queued_rerun_to_new_library() {
        let (lib_a, dir_a) = seeded_library("fs-switch-a");
        let (lib_b, dir_b) = seeded_library("fs-switch-b");
        let lib_a = Arc::new(lib_a);
        let lib_b = Arc::new(lib_b);
        let cancel_a = Arc::new(AtomicBool::new(false));
        let mut c = Coordinator {
            snapshot: AutoMatchSnapshot {
                running: true,
                status_line: "Scanning A…".into(),
                stats: PoolStats {
                    total_scripts: 5,
                    ..Default::default()
                },
                reviews: Vec::new(),
            },
            queued_rerun: true,
            pending_focus: vec![ItemId(101)],
            pending_lib: Some(Arc::clone(&lib_a)),
            pending_wake: None,
            active_db_path: Some(lib_a.db_path.clone()),
            allow_writes: true,
            snapshot_epoch: 1,
            stats_refresh_in_flight: false,
            last_stats_key: None,
            cancel: Arc::clone(&cancel_a),
        };

        // Simulate switching from Library A to Library B while A's worker is still running:
        // cancel_a flips true, old pending_focus/queued_rerun are cleared, epoch bumps.
        c.cancel.store(true, Ordering::Release);
        c.queued_rerun = false;
        c.pending_focus.clear();
        c.pending_lib = None;
        c.active_db_path = Some(lib_b.db_path.clone());
        c.snapshot_epoch += 1;
        c.snapshot.stats = PoolStats::default();
        c.snapshot.status_line.clear();

        assert!(cancel_a.load(Ordering::Acquire));

        // Now a scan for Library B arrives while A's thread is winding down.
        c.queued_rerun = true;
        c.pending_lib = Some(Arc::clone(&lib_b));
        c.pending_focus.push(ItemId(202));

        // Worker A finishes its cancelled iteration with stale Library A stats.
        let next = finish_scan_iteration(
            &mut c,
            &lib_a,
            &None,
            &cancel_a,
            ScanIterationOutcome {
                start_epoch: 1,
                post_epoch: 1,
                publish_payload: Some((
                    PoolStats {
                        total_scripts: 5,
                        ..Default::default()
                    },
                    Vec::new(),
                )),
                status_line: "Last scan: 1 matched".into(),
            },
        );
        // Stale Library A stats were NOT published.
        assert_eq!(c.snapshot.stats.total_scripts, 0);
        // Next iteration switches to Library B with a fresh uncancelled token and only B's focus IDs!
        let (next_lib, _, next_cancel) = next.expect("queued Library B scan must run");
        assert_eq!(next_lib.db_path, lib_b.db_path);
        assert!(!next_cancel.load(Ordering::Acquire));
        assert_eq!(c.pending_focus, vec![ItemId(202)]);
        assert!(c.snapshot.running);

        // Calling `on_library_switched` on the global coordinator clears state safely.
        on_library_switched(Some(lib_b.db_path.clone()));
        let snap = snapshot();
        assert_eq!(snap.stats.total_scripts, 0);
        assert!(snap.reviews.is_empty());

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn refresh_stats_rejects_stale_epoch_and_closed_or_switched_library() {
        let (lib_a, dir_a) = seeded_library("fs-refresh-stale-a");
        let (lib_b, dir_b) = seeded_library("fs-refresh-stale-b");

        let stats = PoolStats {
            total_scripts: 3,
            matched_scripts: 2,
            stitched_scripts: 0,
            review_count: 1,
        };
        let mut c = Coordinator {
            snapshot: AutoMatchSnapshot::default(),
            queued_rerun: false,
            pending_focus: Vec::new(),
            pending_lib: None,
            pending_wake: None,
            active_db_path: None,
            allow_writes: true,
            snapshot_epoch: 5,
            stats_refresh_in_flight: false,
            last_stats_key: None,
            cancel: Arc::new(AtomicBool::new(false)),
        };

        // 1. active_db_path == None (library closed): must reject & NEVER set active_db_path.
        assert!(!publish_direct_stats_refresh(
            &mut c,
            &lib_a.db_path,
            5,
            stats,
            Vec::new(),
        ));
        assert!(c.active_db_path.is_none());
        assert_eq!(c.snapshot.stats.total_scripts, 0);

        // 2. Active library matches, but epoch bumped (folder re-lock / App Lock): must reject.
        c.active_db_path = Some(lib_a.db_path.clone());
        c.snapshot_epoch = 6;
        assert!(!publish_direct_stats_refresh(
            &mut c,
            &lib_a.db_path,
            5,
            stats,
            Vec::new(),
        ));
        assert_eq!(c.snapshot.stats.total_scripts, 0);

        // 3. Switched to Library B: stale Library A refresh must reject.
        c.active_db_path = Some(lib_b.db_path.clone());
        assert!(!publish_direct_stats_refresh(
            &mut c,
            &lib_a.db_path,
            6,
            stats,
            Vec::new(),
        ));
        assert_eq!(c.snapshot.stats.total_scripts, 0);

        // 4. Matching active library and exact epoch succeeds.
        assert!(publish_direct_stats_refresh(
            &mut c,
            &lib_b.db_path,
            6,
            stats,
            Vec::new(),
        ));
        assert_eq!(c.snapshot.stats.total_scripts, 3);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn background_scan_if_active_refuses_stale_library_read_only_and_disabled_state() {
        let (lib_a, dir_a) = seeded_library("fs-bg-active-a");
        let (lib_b, dir_b) = seeded_library("fs-bg-active-b");
        let lib_a = Arc::new(lib_a);
        let lib_b = Arc::new(lib_b);
        let mut c = Coordinator {
            snapshot: AutoMatchSnapshot::default(),
            queued_rerun: false,
            pending_focus: Vec::new(),
            pending_lib: None,
            pending_wake: None,
            active_db_path: Some(lib_b.db_path.clone()),
            allow_writes: true,
            snapshot_epoch: 1,
            stats_refresh_in_flight: false,
            last_stats_key: None,
            cancel: Arc::new(AtomicBool::new(false)),
        };

        // 1. Stale background worker for Library A must NOT hijack active_db_path from Library B.
        assert!(prepare_scan_trigger(&mut c, &lib_a, vec![ItemId(1)], &None, false).is_none());
        assert_eq!(c.active_db_path.as_deref(), Some(lib_b.db_path.as_path()));
        assert!(!c.snapshot.running);
        assert!(c.pending_focus.is_empty());

        // 2. When Read-Only Mode or plugin disable flips allow_writes -> false, background
        //    workers for Library B are refused and any running scan is cancelled.
        let running_cancel = Arc::clone(&c.cancel);
        apply_runtime_state(&mut c, false, Some(lib_b.db_path.as_path()));
        assert!(running_cancel.load(Ordering::Acquire));
        assert!(!c.allow_writes);
        assert!(prepare_scan_trigger(&mut c, &lib_b, vec![ItemId(2)], &None, false).is_none());
        assert!(!c.snapshot.running);

        // 3. When library closes (active_db = None), background triggers are refused.
        apply_runtime_state(&mut c, true, None);
        assert!(c.active_db_path.is_none());
        assert!(prepare_scan_trigger(&mut c, &lib_b, vec![ItemId(3)], &None, false).is_none());

        // 4. When Library B is active and writable, background trigger succeeds.
        apply_runtime_state(&mut c, true, Some(lib_b.db_path.as_path()));
        let started = prepare_scan_trigger(&mut c, &lib_b, vec![ItemId(4)], &None, false);
        assert!(matches!(started, Some((true, _))));
        assert!(c.snapshot.running);
        assert_eq!(c.pending_focus, vec![ItemId(4)]);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn startup_cancellation_preserves_pending_library_focus_without_stealing() {
        let (lib_a, dir_a) = seeded_library("fs-startup-race-a");
        let (lib_b, dir_b) = seeded_library("fs-startup-race-b");
        let lib_a = Arc::new(lib_a);
        let lib_b = Arc::new(lib_b);
        let mut c = Coordinator {
            snapshot: AutoMatchSnapshot::default(),
            queued_rerun: false,
            pending_focus: Vec::new(),
            pending_lib: None,
            pending_wake: None,
            active_db_path: None,
            allow_writes: true,
            snapshot_epoch: 0,
            stats_refresh_in_flight: false,
            last_stats_key: None,
            cancel: Arc::new(AtomicBool::new(false)),
        };

        // Step 1: UI spawns worker for Library A with focus [101].
        let (spawned_a, cancel_a) =
            prepare_scan_trigger(&mut c, &lib_a, vec![ItemId(101)], &None, true).unwrap();
        assert!(spawned_a);
        assert!(c.snapshot.running);

        // Step 2: BEFORE Worker A enters its loop, user switches to Library B and triggers a scan
        // with focus [202, 203].
        apply_runtime_state(&mut c, true, Some(lib_b.db_path.as_path()));
        let (spawned_b, _) =
            prepare_scan_trigger(&mut c, &lib_b, vec![ItemId(202), ItemId(203)], &None, true)
                .unwrap();
        assert!(!spawned_b); // Queued onto running worker thread.
        assert!(cancel_a.load(Ordering::Acquire));
        assert_eq!(c.pending_focus, vec![ItemId(202), ItemId(203)]);

        // Step 3: Worker A finally reaches `begin_scan_iteration`: it MUST return `None` and MUST
        // NOT steal Library B's `pending_focus`!
        assert!(begin_scan_iteration(&mut c, &lib_a.db_path, &cancel_a).is_none());
        assert_eq!(c.pending_focus, vec![ItemId(202), ItemId(203)]);

        // Step 4: Worker A falls straight into `finish_scan_iteration` and hands off to Library B
        // with a fresh cancel token and Library B's `pending_focus` completely intact!
        let epoch = c.snapshot_epoch;
        let (next_lib, _, cancel_b) = finish_scan_iteration(
            &mut c,
            &lib_a,
            &None,
            &cancel_a,
            ScanIterationOutcome {
                start_epoch: epoch,
                post_epoch: epoch,
                publish_payload: None,
                status_line: String::new(),
            },
        )
        .expect("pending Library B must take over");
        assert_eq!(next_lib.db_path, lib_b.db_path);
        assert!(!cancel_b.load(Ordering::Acquire));

        let (run_focus_b, _) = begin_scan_iteration(&mut c, &next_lib.db_path, &cancel_b)
            .expect("Library B iteration must begin");
        assert_eq!(run_focus_b, vec![ItemId(202), ItemId(203)]);

        let _ = std::fs::remove_dir_all(dir_a);
        let _ = std::fs::remove_dir_all(dir_b);
    }

    #[test]
    fn variant_conflict_prevents_en_script_from_matching_jp_video() {
        let script_parsed = normalize::parse_name("[Totonito] Alya - EN Version", None, None);
        let row = PoolScriptRow {
            hash: "0".repeat(64),
            original_name: "[Totonito] Alya - EN Version".into(),
            axis: "main".into(),
            group_key: String::new(),
            creator_norm: "totonito".into(),
            series_norm: String::new(),
            title_norm: "alya".into(),
            date_ymd: None,
            variant_flags: "en".into(),
            duration_ms: 60_000,
            metadata_duration_ms: None,
            action_count: 10,
            chapters_json: "[]".into(),
            pauses_json: "[]".into(),
            speed_env: Vec::new(),
            matched_item_id: None,
            match_kind: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let vid_en = VideoCandidate {
            id: ItemId(1),
            name: "[Totonito] Alya - EN Version".into(),
            duration_ms: 60_000,
            folder_names_lower: vec!["totonito".into()],
            tags_lower: Vec::new(),
            parsed: normalize::parse_name("[Totonito] Alya - EN Version", None, None),
        };
        let vid_jp = VideoCandidate {
            id: ItemId(2),
            name: "[Totonito] Alya - JAP Version".into(),
            duration_ms: 60_000,
            folder_names_lower: vec!["totonito".into()],
            tags_lower: Vec::new(),
            parsed: normalize::parse_name("[Totonito] Alya - JAP Version", None, None),
        };
        let sc_en = score_1to1(&row, &script_parsed, &vid_en);
        let sc_jp = score_1to1(&row, &script_parsed, &vid_jp);
        assert!(sc_en > sc_jp + 0.25, "en={sc_en} jp={sc_jp}");
    }
}
