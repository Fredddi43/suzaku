//! "Resume where you left off" for videos: the last position per file, kept in Suzaku's own data
//! folder (`video_resume.json`), never in the library.
//!
//! The in-memory map is the source of truth while the app runs. The file is read once, the first
//! time a video opens (a few KB), and rewritten by a background thread a moment after the
//! position changes, so the UI thread never waits on a disk write. Entries are keyed by file path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Positions earlier than this are not worth resuming.
pub const MIN_RESUME_MS: u64 = 5_000;
/// A clip watched to within this of its end counts as finished and restarts from zero.
pub const END_MARGIN_MS: u64 = 10_000;
/// Most remembered files; the least recently played are dropped first.
pub const MAX_ENTRIES: usize = 500;
/// How long a change waits before it is written, so playback does not write continuously.
const WRITE_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub pos_ms: u64,
    pub dur_ms: u64,
    /// Monotonic stamp of the last update (orders eviction).
    pub stamp: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeStore {
    entries: HashMap<String, Entry>,
    #[serde(default)]
    clock: u64,
}

impl ResumeStore {
    /// The position to resume at, or `None` for a clip that is new, nearly at its start or
    /// effectively finished.
    pub fn lookup(&self, key: &str) -> Option<u64> {
        let e = self.entries.get(key)?;
        usable(e.pos_ms, e.dur_ms).then_some(e.pos_ms)
    }

    /// Records the playback position. A position that is not resumable (start or end of the
    /// clip) removes the entry so finished videos start over. Returns whether anything changed.
    pub fn record(&mut self, key: &str, pos_ms: u64, dur_ms: u64) -> bool {
        if !usable(pos_ms, dur_ms) {
            return self.entries.remove(key).is_some();
        }
        if self
            .entries
            .get(key)
            .is_some_and(|e| e.pos_ms == pos_ms && e.dur_ms == dur_ms)
        {
            return false;
        }
        self.clock += 1;
        self.entries.insert(
            key.to_string(),
            Entry {
                pos_ms,
                dur_ms,
                stamp: self.clock,
            },
        );
        if self.entries.len() > MAX_ENTRIES
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.stamp)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        true
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Whether `pos_ms` of a `dur_ms` clip is worth resuming at. An unknown duration only needs the
/// minimum position.
pub fn usable(pos_ms: u64, dur_ms: u64) -> bool {
    pos_ms >= MIN_RESUME_MS && (dur_ms == 0 || pos_ms + END_MARGIN_MS < dur_ms)
}

fn store_path() -> Option<PathBuf> {
    crate::library::LiveLibrary::user_dir().map(|d| d.join("video_resume.json"))
}

struct Global {
    store: ResumeStore,
    loaded: bool,
    dirty: bool,
    writer_running: bool,
}

fn global() -> &'static Mutex<Global> {
    static G: OnceLock<Mutex<Global>> = OnceLock::new();
    G.get_or_init(|| {
        Mutex::new(Global {
            store: ResumeStore::default(),
            loaded: false,
            dirty: false,
            writer_running: false,
        })
    })
}

fn ensure_loaded(g: &mut Global) {
    if g.loaded {
        return;
    }
    g.loaded = true;
    if let Some(path) = store_path()
        && let Ok(bytes) = std::fs::read(path)
        && let Ok(store) = serde_json::from_slice::<ResumeStore>(&bytes)
    {
        g.store = store;
    }
}

fn key_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The saved resume position for `path`.
pub fn lookup(path: &Path) -> Option<u64> {
    let mut g = global().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut g);
    g.store.lookup(&key_of(path))
}

/// Notes the current position of `path`; the write happens on a background thread.
pub fn note(path: &Path, pos_ms: u64, dur_ms: u64) {
    let mut g = global().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut g);
    if !g.store.record(&key_of(path), pos_ms, dur_ms) {
        return;
    }
    g.dirty = true;
    if g.writer_running {
        return;
    }
    g.writer_running = true;
    drop(g);
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(WRITE_DELAY);
            let snapshot = {
                let mut g = global().lock().unwrap_or_else(|e| e.into_inner());
                if !g.dirty {
                    g.writer_running = false;
                    return;
                }
                g.dirty = false;
                g.store.clone()
            };
            if let Some(path) = store_path() {
                write_atomic(&path, &snapshot);
            }
        }
    });
}

fn write_atomic(path: &Path, store: &ResumeStore) {
    let Ok(json) = serde_json::to_vec(store) else {
        return;
    };
    // Resume points are a convenience: no fsync, but never a torn or shared temp file.
    let _ =
        phoenix_core::atomic_fs::write(path, &json, phoenix_core::atomic_fs::WriteOptions::CACHE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes_only_mid_clip_positions() {
        let mut s = ResumeStore::default();
        assert!(!s.record("a", 2_000, 60_000), "too early to matter");
        assert_eq!(s.lookup("a"), None);
        assert!(s.record("a", 20_000, 60_000));
        assert_eq!(s.lookup("a"), Some(20_000));
        assert!(!s.record("a", 20_000, 60_000), "no change, no write");
    }

    #[test]
    fn finishing_a_clip_forgets_it() {
        let mut s = ResumeStore::default();
        s.record("a", 20_000, 60_000);
        assert!(
            s.record("a", 55_000, 60_000),
            "within 10 s of the end clears"
        );
        assert_eq!(s.lookup("a"), None);
        assert!(s.is_empty());
    }

    #[test]
    fn unknown_duration_keeps_the_position() {
        let mut s = ResumeStore::default();
        s.record("a", 30_000, 0);
        assert_eq!(s.lookup("a"), Some(30_000));
    }

    #[test]
    fn oldest_entry_is_evicted_past_the_cap() {
        let mut s = ResumeStore::default();
        for i in 0..=MAX_ENTRIES {
            s.record(&format!("f{i}"), 20_000 + i as u64, 100_000_000);
        }
        assert_eq!(s.len(), MAX_ENTRIES);
        assert_eq!(s.lookup("f0"), None);
        assert!(s.lookup(&format!("f{MAX_ENTRIES}")).is_some());
    }

    #[test]
    fn store_round_trips_through_json() {
        let mut s = ResumeStore::default();
        s.record("a", 20_000, 60_000);
        let back: ResumeStore = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }
}
