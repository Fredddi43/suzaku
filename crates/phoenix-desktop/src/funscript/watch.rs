//! Dedicated background Watched Script Folder monitor for the Funscript plugin (`Decision 2`).
//!
//! Watches a user-configured directory (e.g. `Downloads`) for `.funscript` files and `.zip`
//! archives containing `.funscript` entries.
//! - Uses a persistent seen-index (`<data_dir>/funscripts/watch_seen.tsv`) of `(path, size, mtime_ns)`
//!   so when `remove_source_after_import == false` (the default), kept files are never re-imported
//!   across restarts.
//! - Inspects `.zip` Central Directories first (`<1 ms` even on multi-gigabyte non-script archives).
//! - When `remove_source_after_import == true`, removes the source file ONLY after every script in
//!   it is verified & persisted in `funscript_pool`, and ONLY if the file is either a standalone
//!   `.funscript` or a **pure funscript `.zip` pack** (zero non-script/non-doc entries). Mixed
//!   `.zip` archives are NEVER deleted!

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use phoenix_db::funscript::{get_pool_script, pool_path};
use phoenix_db::layout::require_plain;
use phoenix_media::funscript::zip_pack;

use crate::auto_import::{is_transient_name, paths_overlap};
use crate::library::LiveLibrary;

use super::{automatch, pool, settings};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const SETTLE_FOR: Duration = Duration::from_millis(1_500);
const MAX_SCAN_FILES: usize = 20_000;

#[derive(Clone, PartialEq, Eq)]
struct SyncKey {
    enabled: bool,
    read_only: bool,
    watch_folder: String,
    remove_source: bool,
    db_path: Option<PathBuf>,
    library_root: Option<PathBuf>,
}

struct WatchState {
    last_key: Option<SyncKey>,
    active: Option<ActiveWatch>,
}

struct ActiveWatch {
    dir: PathBuf,
    db_path: PathBuf,
    remove_source: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

fn slot() -> &'static Mutex<WatchState> {
    static SLOT: OnceLock<Mutex<WatchState>> = OnceLock::new();
    SLOT.get_or_init(|| {
        Mutex::new(WatchState {
            last_key: None,
            active: None,
        })
    })
}

/// Stops any running watched script folder thread (plugin disabled, read-only, library closed, exit).
pub fn stop() {
    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    guard.last_key = None;
    if let Some(active) = guard.active.take() {
        active.stop.store(true, Ordering::Release);
    }
}

/// Reconciles the watched script folder worker with the current plugin settings and open library.
///
/// Short-circuits in memory without touching the filesystem whenever the inputs are unchanged so
/// per-frame UI polling never stalls on `stat` / `canonicalize`.
pub fn sync(
    plugin_enabled: bool,
    read_only: bool,
    lib: Option<&Arc<LiveLibrary>>,
    wake: Option<rune::Waker>,
) {
    let s = settings::get();
    let watch_dir = s.watch_folder.trim().to_string();
    let key = SyncKey {
        enabled: plugin_enabled,
        read_only,
        watch_folder: watch_dir.clone(),
        remove_source: s.remove_source_after_import,
        db_path: lib.map(|l| l.db_path.clone()),
        library_root: lib.and_then(|l| l.library_root.clone()),
    };

    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    if guard.last_key.as_ref() == Some(&key) {
        return;
    }
    guard.last_key = Some(key);

    let Some(lib) = lib.filter(|_| plugin_enabled && !read_only && !watch_dir.is_empty()) else {
        if let Some(active) = guard.active.take() {
            active.stop.store(true, Ordering::Release);
        }
        return;
    };
    let dir = PathBuf::from(&watch_dir);
    if let Some(active) = guard.active.as_ref()
        && active.dir == dir
        && active.db_path == lib.db_path
    {
        active
            .remove_source
            .store(s.remove_source_after_import, Ordering::Relaxed);
        return;
    }
    if let Some(prev) = guard.active.take() {
        prev.stop.store(true, Ordering::Release);
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let remove_flag = Arc::new(AtomicBool::new(s.remove_source_after_import));
    let lib_clone = Arc::clone(lib);
    let dir_clone = dir.clone();
    let stop_clone = Arc::clone(&stop_flag);
    let remove_clone = Arc::clone(&remove_flag);
    let _ = std::thread::Builder::new()
        .name("suzaku-funscript-watch".into())
        .spawn(move || {
            // Perform filesystem validation off the UI thread before watching.
            if !is_safe_watch_dir(&dir_clone, &lib_clone) {
                return;
            }
            run_loop(dir_clone, lib_clone, remove_clone, stop_clone, wake);
        });

    guard.active = Some(ActiveWatch {
        dir,
        db_path: lib.db_path.clone(),
        remove_source: remove_flag,
        stop: stop_flag,
    });
}

fn is_safe_watch_dir(dir: &Path, lib: &LiveLibrary) -> bool {
    if !dir.is_dir() {
        return false;
    }
    if paths_overlap(dir, lib.data_dir()) {
        return false;
    }
    if let Some(root) = &lib.library_root
        && paths_overlap(dir, root)
    {
        return false;
    }
    true
}

fn seen_index_path(data_dir: &Path) -> PathBuf {
    data_dir.join("funscripts").join("watch_seen.tsv")
}

fn load_seen(path: &Path) -> HashMap<PathBuf, (u64, u64)> {
    let mut map = HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return map;
    };
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(sz), Some(mt), Some(p)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(sz), Ok(mt)) = (sz.parse::<u64>(), mt.parse::<u64>()) {
            map.insert(PathBuf::from(p), (sz, mt));
        }
    }
    map
}

fn save_seen(path: &Path, map: &HashMap<PathBuf, (u64, u64)>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut lines = String::new();
    let mut entries: Vec<(&PathBuf, &(u64, u64))> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    for (p, (sz, mt)) in entries {
        lines.push_str(&format!("{sz}\t{mt}\t{}\n", p.to_string_lossy()));
    }
    let _ = phoenix_core::atomic_fs::write(
        path,
        lines.as_bytes(),
        phoenix_core::atomic_fs::WriteOptions::DURABLE,
    );
}

fn stat_key(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.is_symlink() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    Some((meta.len(), mtime_ns))
}

/// Scans `dir` once for candidate `.funscript` and `.zip` files (non-symlink, non-transient).
fn collect_candidates(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut visited = 0usize;
    while let Some(cur) = stack.pop() {
        if visited >= MAX_SCAN_FILES {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited >= MAX_SCAN_FILES {
                break;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_transient_name(name) {
                continue;
            }
            if ft.is_dir() {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".library") || lower.ends_with(".info") {
                    continue;
                }
                stack.push(path);
            } else if ft.is_file() && (pool::is_funscript_path(&path) || pool::is_zip_path(&path)) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Processes a single settled watched file. Returns `true` if at least one script was newly ingested.
pub(crate) fn process_watched_file(
    lib: &LiveLibrary,
    path: &Path,
    remove_source: bool,
) -> std::io::Result<(bool, bool)> {
    // Returns (mark_seen, ingested_any_new)
    if require_plain(path).is_err() {
        return Ok((true, false));
    }
    if pool::is_funscript_path(path) {
        let Ok((hash, is_new)) = pool::ingest_funscript_file(lib, path) else {
            return Ok((false, false));
        };
        let verified = verify_persisted_hashes(lib, std::slice::from_ref(&hash));
        if remove_source && verified {
            let _ = std::fs::remove_file(path);
            return Ok((false, is_new));
        }
        return Ok((true, is_new));
    }
    if pool::is_zip_path(path) {
        // Fast Central-Directory check before touching compressed streams.
        let Ok(insp) = zip_pack::inspect_zip_path(path) else {
            return Ok((true, false));
        };
        if insp.funscript_entries == 0 {
            return Ok((true, false));
        }
        let Ok((insp, report)) = pool::ingest_zip_file(lib, path) else {
            return Ok((false, false));
        };
        let all_ok = report.errors.is_empty()
            && !report.hashes.is_empty()
            && verify_persisted_hashes(lib, &report.hashes);
        // NEVER delete a mixed `.zip` containing videos, images, games, executables, or archives!
        if remove_source && insp.is_pure_funscript_pack && all_ok {
            let _ = std::fs::remove_file(path);
            return Ok((false, report.scripts_added > 0));
        }
        return Ok((true, report.scripts_added > 0));
    }
    Ok((true, false))
}

fn verify_persisted_hashes(lib: &LiveLibrary, hashes: &[String]) -> bool {
    let db = lib.aux();
    for hash in hashes {
        let Some(p) = pool_path(lib.data_dir(), hash) else {
            return false;
        };
        if !p.is_file() {
            return false;
        }
        if !matches!(get_pool_script(db.conn(), hash), Ok(Some(_))) {
            return false;
        }
    }
    true
}

fn run_loop(
    dir: PathBuf,
    lib: Arc<LiveLibrary>,
    remove_source: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    wake: Option<rune::Waker>,
) {
    let seen_file = seen_index_path(lib.data_dir());
    let mut seen = load_seen(&seen_file);
    let mut pending: HashMap<PathBuf, ((u64, u64), Instant)> = HashMap::new();

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let candidates = collect_candidates(&dir);
        let mut dirty_seen = false;
        let mut ingested_any = false;

        for path in candidates {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let Some(key) = stat_key(&path) else {
                continue;
            };
            if key.0 == 0 {
                continue;
            }
            if seen.get(&path) == Some(&key) {
                pending.remove(&path);
                continue;
            }
            let settled = match pending.get(&path) {
                Some(&(prev_key, since)) if prev_key == key => {
                    now.duration_since(since) >= SETTLE_FOR
                }
                _ => {
                    pending.insert(path.clone(), (key, now));
                    false
                }
            };
            if !settled {
                continue;
            }
            pending.remove(&path);
            let remove = remove_source.load(Ordering::Relaxed);
            if let Ok((mark_seen, added)) = process_watched_file(&lib, &path, remove) {
                if mark_seen {
                    seen.insert(path, key);
                    dirty_seen = true;
                }
                if added {
                    ingested_any = true;
                }
            }
        }

        if dirty_seen {
            save_seen(&seen_file, &seen);
        }
        if ingested_any && !stop.load(Ordering::Acquire) {
            automatch::trigger_background_scan_if_active(
                Arc::clone(&lib),
                Vec::new(),
                wake.clone(),
            );
        }

        // Sleep in small increments so `stop()` exits promptly.
        for _ in 0..10 {
            if stop.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(POLL_INTERVAL / 10);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    use crate::library::tests::seeded_library;

    const SAMPLE_SCRIPT: &[u8] =
        br#"{"version":"1.0","actions":[{"at":0,"pos":10},{"at":500,"pos":90},{"at":1000,"pos":10}]}"#;

    #[test]
    fn watched_folder_keeps_files_by_default_and_never_deletes_mixed_zip() {
        let (lib, lib_dir) = seeded_library("fs-watch");
        let watch_dir = tempfile::tempdir().unwrap();

        // 1. Standalone funscript with remove_source = false -> kept on disk.
        let standalone = watch_dir.path().join("clip.funscript");
        std::fs::write(&standalone, SAMPLE_SCRIPT).unwrap();
        let (mark_seen, added) = process_watched_file(&lib, &standalone, false).unwrap();
        assert!(mark_seen);
        assert!(added);
        assert!(standalone.is_file(), "default must keep source file");

        // 2. Standalone funscript with remove_source = true -> removed after verification.
        let standalone2 = watch_dir.path().join("clip2.funscript");
        std::fs::write(&standalone2, SAMPLE_SCRIPT).unwrap();
        let (mark_seen, _) = process_watched_file(&lib, &standalone2, true).unwrap();
        assert!(!mark_seen);
        assert!(
            !standalone2.exists(),
            "remove_source=true deletes standalone .funscript"
        );

        // 3. Pure funscript zip with remove_source = true -> removed after verification.
        let pure_zip = watch_dir.path().join("pure.zip");
        {
            let f = std::fs::File::create(&pure_zip).unwrap();
            let mut w = zip::ZipWriter::new(f);
            w.start_file("a.funscript", SimpleFileOptions::default())
                .unwrap();
            w.write_all(SAMPLE_SCRIPT).unwrap();
            w.start_file("README.txt", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"hi").unwrap();
            w.finish().unwrap();
        }
        let _ = process_watched_file(&lib, &pure_zip, true).unwrap();
        assert!(
            !pure_zip.exists(),
            "pure funscript zip is removed when remove_source=true"
        );

        // 4. Mixed zip (contains a video!) with remove_source = true -> NEVER removed!
        let mixed_zip = watch_dir.path().join("mixed.zip");
        {
            let f = std::fs::File::create(&mixed_zip).unwrap();
            let mut w = zip::ZipWriter::new(f);
            w.start_file("b.funscript", SimpleFileOptions::default())
                .unwrap();
            w.write_all(SAMPLE_SCRIPT).unwrap();
            w.start_file("video.mp4", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"video-bytes").unwrap();
            w.finish().unwrap();
        }
        let (mark_seen, _) = process_watched_file(&lib, &mixed_zip, true).unwrap();
        assert!(mark_seen);
        assert!(mixed_zip.is_file(), "mixed zip must NEVER be deleted");

        let _ = std::fs::remove_dir_all(lib_dir);
    }
}
