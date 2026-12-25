//! Tiered thumbnail store: `T0` compact placeholder, `T1` 256px sharded WebP pack, `T2` 1024px
//! disk LRU.
//!
//! `T0` payloads are produced by [`encode_placeholder`]: a versioned 25-byte luminance contract
//! owned by this crate, not the ThumbHash wire format. Clients must decode it with
//! [`decode_placeholder`] until the tier moves to full ThumbHash. `T2` entries are evicted least
//! recently used first, where both reads and writes refresh recency.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use phoenix_core::atomic_fs::{self, WriteOptions};
use phoenix_core::{ItemId, PhoenixError, Result};
use phoenix_protocol::ThumbTier;

pub trait ThumbnailStore: Send + Sync {
    fn get_thumb(&self, item_id: ItemId, tier: ThumbTier) -> Result<Option<Vec<u8>>>;
    fn put_thumb(&self, item_id: ItemId, tier: ThumbTier, bytes: &[u8]) -> Result<()>;
}

const T0_DIR: &str = "t0";
const T1_DIR: &str = "t1";
const T2_DIR: &str = "t2";
const SHARD_BUCKETS: u32 = 256;

/// Version byte prefixed to every `T0` placeholder payload.
const PLACEHOLDER_VERSION: u8 = 1;
const PLACEHOLDER_COLS: usize = 6;
const PLACEHOLDER_ROWS: usize = 4;
/// Encoded size of a `T0` placeholder: version byte plus a 6x4 luminance grid.
/// Encoded size of a `T0` placeholder: version byte plus a 6x4 luminance grid.
pub const T0_PLACEHOLDER_BYTES: usize = 1 + PLACEHOLDER_COLS * PLACEHOLDER_ROWS;

/// One candidate `T2` cache entry: last-write time, size on disk, and path.
type T2Entry = (SystemTime, u64, PathBuf);

type T2RootLock = Arc<Mutex<Option<u64>>>;

/// Serializes `T2` writes with eviction per cache root and caches the tracked byte total so
/// writes under budget avoid walking all 256 shard subdirectories on every thumbnail.
static T2_LOCKS: OnceLock<Mutex<HashMap<PathBuf, T2RootLock>>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct ShardedThumbStore {
    pub cache_root: PathBuf,
    pub t2_budget_bytes: u64,
}

impl ShardedThumbStore {
    pub fn new(cache_root: impl Into<PathBuf>, t2_budget_bytes: u64) -> Self {
        Self {
            cache_root: cache_root.into(),
            t2_budget_bytes,
        }
    }

    /// Inline placeholder digest, sharded `256` ways.
    pub fn t0_path(&self, item_id: ItemId) -> PathBuf {
        self.tier_path(T0_DIR, item_id, "th")
    }

    /// 256-bucket grid thumbnail shard.
    pub fn t1_path(&self, item_id: ItemId) -> PathBuf {
        self.tier_path(T1_DIR, item_id, "bin")
    }

    /// On-demand preview cache entry, evicted least recently used first.
    pub fn t2_path(&self, item_id: ItemId) -> PathBuf {
        self.tier_path(T2_DIR, item_id, "bin")
    }

    fn tier_path(&self, tier_dir: &str, item_id: ItemId, extension: &str) -> PathBuf {
        self.cache_root
            .join(tier_dir)
            .join(shard_name(item_id))
            .join(format!("{}.{extension}", item_id.0))
    }

    /// Removes every cached tier for `item_id`; missing files are not an error.
    #[cfg(test)]
    pub(crate) fn delete_thumbs(&self, item_id: ItemId) -> Result<()> {
        remove_if_present(&self.t0_path(item_id))?;
        remove_if_present(&self.t1_path(item_id))?;
        let lock = t2_lock_for(&self.cache_root);
        let mut tracked = lock_t2(&lock);
        let t2 = self.t2_path(item_id);
        let old_len = fs::metadata(&t2).map(|m| m.len()).unwrap_or(0);
        remove_if_present(&t2)?;
        if let Some(cur) = *tracked {
            *tracked = Some(cur.saturating_sub(old_len));
        }
        Ok(())
    }

    /// Total bytes currently held by the `T2` preview cache.
    #[cfg(test)]
    pub(crate) fn t2_used_bytes(&self) -> Result<u64> {
        Ok(self.t2_entries()?.0)
    }

    fn enforce_t2_budget(&self) -> Result<u64> {
        let (mut total, mut entries) = self.t2_entries()?;
        if total <= self.t2_budget_bytes {
            return Ok(total);
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        for (_, len, path) in entries {
            if total <= self.t2_budget_bytes {
                break;
            }
            remove_if_present(&path)?;
            total = total.saturating_sub(len);
        }
        Ok(total)
    }

    fn t2_entries(&self) -> Result<(u64, Vec<T2Entry>)> {
        let mut total = 0_u64;
        let mut entries = Vec::new();
        collect_files(&self.cache_root.join(T2_DIR), &mut total, &mut entries)?;
        Ok((total, entries))
    }
}

impl ThumbnailStore for ShardedThumbStore {
    fn get_thumb(&self, item_id: ItemId, tier: ThumbTier) -> Result<Option<Vec<u8>>> {
        match tier {
            ThumbTier::T0ThumbHash => read_optional(&self.t0_path(item_id)),
            ThumbTier::T1Grid => read_optional(&self.t1_path(item_id)),
            ThumbTier::T2Preview => {
                let path = self.t2_path(item_id);
                let bytes = read_optional(&path)?;
                if bytes.is_some() {
                    touch_modified(&path);
                }
                Ok(bytes)
            }
        }
    }

    fn put_thumb(&self, item_id: ItemId, tier: ThumbTier, bytes: &[u8]) -> Result<()> {
        match tier {
            ThumbTier::T0ThumbHash => write_atomic(&self.t0_path(item_id), bytes),
            ThumbTier::T1Grid => write_atomic(&self.t1_path(item_id), bytes),
            ThumbTier::T2Preview => {
                let lock = t2_lock_for(&self.cache_root);
                let mut tracked = lock_t2(&lock);
                let path = self.t2_path(item_id);
                let old_len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                write_atomic(&path, bytes)?;
                let next_total = tracked.map(|cur| {
                    cur.saturating_sub(old_len)
                        .saturating_add(bytes.len() as u64)
                });
                if next_total.is_none_or(|total| total > self.t2_budget_bytes) {
                    let remaining = self.enforce_t2_budget()?;
                    *tracked = Some(remaining);
                } else {
                    *tracked = next_total;
                }
                Ok(())
            }
        }
    }
}

/// Writes `bytes` to `path` through a sibling temp file plus rename, so readers never observe a
/// partially written file. No fsync: a thumbnail lost to a crash is regenerated.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_fs::write(path, bytes, WriteOptions::CACHE.create_parent())?;
    Ok(())
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        // Treat 0-byte files (e.g. after an abrupt power cut) as a cache miss so the thumbnail regenerates.
        Ok(bytes) if bytes.is_empty() => Ok(None),
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Collects regular, non-temporary files below `dir` with their mtime and size.
fn collect_files(dir: &Path, total: &mut u64, entries: &mut Vec<T2Entry>) -> Result<()> {
    let read_dir = match fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in read_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let path = entry.path();
        if file_type.is_dir() {
            collect_files(&path, total, entries)?;
        } else if file_type.is_file() && !is_temp_file(&path) {
            // A concurrent eviction may have removed the file after enumeration.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            *total = total.saturating_add(metadata.len());
            entries.push((
                metadata.modified().unwrap_or(UNIX_EPOCH),
                metadata.len(),
                path,
            ));
        }
    }
    Ok(())
}

fn t2_lock_for(cache_root: &Path) -> T2RootLock {
    let registry = T2_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut registry = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(registry.entry(normalized_root(cache_root)).or_default())
}

/// Resolves symlinks and relative spellings so every store addressing one directory shares a
/// lock.
///
/// The longest existing prefix is canonicalized, so the OS resolves symlinks and `..` exactly as
/// the store's own file operations will. The remaining components are applied in path order,
/// canonicalizing again whenever one exists (a symlink can hide behind a missing directory) and
/// popping the canonical key on `..`.
fn normalized_root(cache_root: &Path) -> PathBuf {
    let absolute = if cache_root.is_absolute() {
        cache_root.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(cache_root),
            Err(_) => cache_root.to_path_buf(),
        }
    };

    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current = absolute.as_path();
    loop {
        if let Ok(canonical) = current.canonicalize() {
            let mut key = canonical;
            for name in suffix.iter().rev() {
                if name == ".." {
                    key.pop();
                } else {
                    key.push(name);
                    // A missing component cannot be a symlink, but a later one can exist.
                    if let Ok(resolved) = key.canonicalize() {
                        key = resolved;
                    }
                }
            }
            return key;
        }
        let Some(component) = current.components().next_back() else {
            return absolute;
        };
        match component {
            std::path::Component::Normal(name) => suffix.push(name.to_os_string()),
            std::path::Component::ParentDir => suffix.push("..".into()),
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return absolute,
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return absolute,
        }
    }
}

fn lock_t2(lock: &T2RootLock) -> MutexGuard<'_, Option<u64>> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Refreshes an entry's recency without touching its contents; a cache miss is not an error.
fn touch_modified(path: &Path) {
    // Open with write permission (without truncating) because `File::set_times` requires
    // `FILE_WRITE_ATTRIBUTES` on Windows; read-only `File::open` fails with access denied there.
    let Ok(file) = fs::OpenOptions::new().write(true).open(path) else {
        return;
    };
    if let Err(err) = file.set_times(fs::FileTimes::new().set_modified(SystemTime::now())) {
        tracing::debug!(
            %err,
            path = %path.display(),
            "cannot refresh thumbnail recency"
        );
    }
}

fn is_temp_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
}

fn shard_name(item_id: ItemId) -> String {
    format!("{:02x}", item_id.0 % SHARD_BUCKETS)
}

/// Encodes a tiny `T0` placeholder payload.
///
/// The layout is explicitly versioned: the first byte is [`PLACEHOLDER_VERSION`], followed by 24
/// box-filtered `Rec. 601` luminance samples laid out as a 6x4 grid. This is the repository's own
/// compact contract, not the ThumbHash wire format: standard ThumbHash consumers must use
/// [`decode_placeholder`] here, and a version byte they do not know is rejected rather than
/// silently rendered as coefficients.
pub fn encode_placeholder(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<[u8; T0_PLACEHOLDER_BYTES]> {
    check_frame(rgba, width, height)?;
    let mut packed = [0_u8; T0_PLACEHOLDER_BYTES];
    packed[0] = PLACEHOLDER_VERSION;
    for gy in 0..PLACEHOLDER_ROWS as u32 {
        let (y0, y1) = block_range(gy, PLACEHOLDER_ROWS as u32, height);
        for gx in 0..PLACEHOLDER_COLS as u32 {
            let (x0, x1) = block_range(gx, PLACEHOLDER_COLS as u32, width);
            let mut sum = 0_u64;
            let mut count = 0_u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let offset = ((y * width + x) * 4) as usize;
                    let luma = 77 * u32::from(rgba[offset])
                        + 150 * u32::from(rgba[offset + 1])
                        + 29 * u32::from(rgba[offset + 2]);
                    sum += u64::from(luma >> 8);
                    count += 1;
                }
            }
            let index = 1 + gy as usize * PLACEHOLDER_COLS + gx as usize;
            packed[index] = (sum / count.max(1)) as u8;
        }
    }
    Ok(packed)
}

/// Stretches an [`encode_placeholder`] payload back into `RGBA8` at the requested size.
pub fn decode_placeholder(bytes: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    if bytes.len() != T0_PLACEHOLDER_BYTES {
        return Err(PhoenixError::InvalidInput(format!(
            "placeholder must be {T0_PLACEHOLDER_BYTES} bytes, got {}",
            bytes.len()
        )));
    }
    if bytes[0] != PLACEHOLDER_VERSION {
        return Err(PhoenixError::InvalidInput(format!(
            "unsupported placeholder version {}, expected {PLACEHOLDER_VERSION}",
            bytes[0]
        )));
    }
    if width == 0 || height == 0 {
        return Err(PhoenixError::InvalidInput(
            "placeholder target dimensions must be non-zero".into(),
        ));
    }
    let grid = &bytes[1..];
    let mut rgba = vec![0_u8; width as usize * height as usize * 4];
    for y in 0..height {
        let gy = (y as f32 + 0.5) * PLACEHOLDER_ROWS as f32 / height as f32 - 0.5;
        for x in 0..width {
            let gx = (x as f32 + 0.5) * PLACEHOLDER_COLS as f32 / width as f32 - 0.5;
            let luma = sample_bilinear(grid, gx, gy);
            let offset = ((y * width + x) * 4) as usize;
            rgba[offset..offset + 4].copy_from_slice(&[luma, luma, luma, 255]);
        }
    }
    Ok(rgba)
}

fn check_frame(rgba: &[u8], width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
        return Err(PhoenixError::InvalidInput(format!(
            "invalid RGBA frame: {width}x{height} with {} bytes",
            rgba.len()
        )));
    }
    Ok(())
}

fn block_range(cell: u32, cells: u32, len: u32) -> (u32, u32) {
    let start = cell * len / cells;
    let end = ((cell + 1) * len / cells).max(start + 1).min(len);
    (start, end)
}

fn sample_bilinear(grid: &[u8], gx: f32, gy: f32) -> u8 {
    let last_col = (PLACEHOLDER_COLS - 1) as f32;
    let last_row = (PLACEHOLDER_ROWS - 1) as f32;
    let x0 = gx.floor().clamp(0.0, last_col);
    let y0 = gy.floor().clamp(0.0, last_row);
    let x1 = (x0 + 1.0).min(last_col);
    let y1 = (y0 + 1.0).min(last_row);
    let tx = (gx - x0).clamp(0.0, 1.0);
    let ty = (gy - y0).clamp(0.0, 1.0);

    let at = |x: f32, y: f32| f32::from(grid[y as usize * PLACEHOLDER_COLS + x as usize]);
    let top = at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx;
    let bottom = at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx;
    (top * (1.0 - ty) + bottom * ty).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread::sleep;
    use std::time::Duration;

    fn solid_rgba(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        color
            .iter()
            .copied()
            .cycle()
            .take(width as usize * height as usize * 4)
            .collect()
    }

    fn files_under(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(read_dir) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    found.push(path);
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn t0_t1_t2_round_trip_uses_sharded_paths_and_deletes_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ShardedThumbStore::new(dir.path(), 1_000_000);
        let item_id = ItemId(0x00AB_CDEF);

        for tier in [
            ThumbTier::T0ThumbHash,
            ThumbTier::T1Grid,
            ThumbTier::T2Preview,
        ] {
            assert_eq!(store.get_thumb(item_id, tier).expect("empty get"), None);
        }

        let placeholder = encode_placeholder(&solid_rgba(16, 16, [200, 40, 10, 255]), 16, 16)
            .expect("placeholder");
        store
            .put_thumb(item_id, ThumbTier::T0ThumbHash, &placeholder)
            .expect("put t0");
        assert_eq!(
            store
                .get_thumb(item_id, ThumbTier::T0ThumbHash)
                .expect("get t0"),
            Some(placeholder.to_vec())
        );

        let grid = vec![7_u8; 32 * 32 * 4];
        store
            .put_thumb(item_id, ThumbTier::T1Grid, &grid)
            .expect("put t1");
        assert_eq!(
            store.get_thumb(item_id, ThumbTier::T1Grid).expect("get t1"),
            Some(grid.clone())
        );

        let preview = vec![9_u8; 1024];
        store
            .put_thumb(item_id, ThumbTier::T2Preview, &preview)
            .expect("put t2");
        assert_eq!(
            store
                .get_thumb(item_id, ThumbTier::T2Preview)
                .expect("get t2"),
            Some(preview.clone())
        );

        assert!(store.t0_path(item_id).is_file());
        assert!(store.t1_path(item_id).is_file());
        assert!(store.t2_path(item_id).is_file());
        let id_text = item_id.0.to_string();
        assert_eq!(
            store.t0_path(item_id),
            dir.path().join(format!("t0/ef/{id_text}.th"))
        );
        assert_eq!(
            store.t1_path(item_id),
            dir.path().join(format!("t1/ef/{id_text}.bin"))
        );
        assert_eq!(
            store.t2_path(item_id),
            dir.path().join(format!("t2/ef/{id_text}.bin"))
        );
        assert_eq!(store.t2_used_bytes().expect("used"), preview.len() as u64);

        store.delete_thumbs(item_id).expect("delete");
        for tier in [
            ThumbTier::T0ThumbHash,
            ThumbTier::T1Grid,
            ThumbTier::T2Preview,
        ] {
            assert_eq!(store.get_thumb(item_id, tier).expect("after delete"), None);
        }
        assert_eq!(store.t2_used_bytes().expect("used"), 0);
        store.delete_thumbs(item_id).expect("delete is idempotent");
    }

    #[test]
    fn writes_are_atomic_overwrite_in_place_and_create_missing_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested_root = dir.path().join("deeply/nested/cache");
        let store = ShardedThumbStore::new(&nested_root, 1024);
        let item_id = ItemId(17);

        store
            .put_thumb(item_id, ThumbTier::T1Grid, b"first payload")
            .expect("first put");
        store
            .put_thumb(item_id, ThumbTier::T1Grid, b"second")
            .expect("overwrite");

        let path = store.t1_path(item_id);
        assert_eq!(fs::read(&path).expect("read"), b"second");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        assert!(
            files_under(&nested_root)
                .iter()
                .all(|file| !is_temp_file(file)),
            "no temp files may survive a write"
        );
        assert_eq!(shard_name(ItemId(0)), "00");
        assert_eq!(shard_name(ItemId(255)), "ff");
        assert_eq!(shard_name(ItemId(256)), "00");
    }

    #[test]
    fn t2_lru_evicts_oldest_entries_to_stay_within_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let budget = 350_u64;
        let store = ShardedThumbStore::new(dir.path(), budget);
        let payload = [42_u8; 100];

        for raw_id in 1..=10_u32 {
            store
                .put_thumb(
                    ItemId(raw_id),
                    ThumbTier::T2Preview,
                    &payload[..raw_id as usize * 10],
                )
                .expect("put");
            assert!(
                store.t2_used_bytes().expect("used") <= budget,
                "budget exceeded after item {raw_id}"
            );
            sleep(Duration::from_millis(25));
        }

        assert_eq!(store.t2_used_bytes().expect("used"), 340);
        assert_eq!(files_under(&dir.path().join(T2_DIR)).len(), 4);
        assert_eq!(
            store
                .get_thumb(ItemId(10), ThumbTier::T2Preview)
                .expect("newest"),
            Some(payload[..100].to_vec())
        );
        assert_eq!(
            store
                .get_thumb(ItemId(1), ThumbTier::T2Preview)
                .expect("oldest"),
            None
        );
    }

    #[test]
    fn t2_budget_smaller_than_any_entry_evicts_everything() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ShardedThumbStore::new(dir.path(), 10);
        store
            .put_thumb(ItemId(1), ThumbTier::T2Preview, &[0_u8; 64])
            .expect("put");
        assert_eq!(store.t2_used_bytes().expect("used"), 0);
        assert_eq!(
            store
                .get_thumb(ItemId(1), ThumbTier::T2Preview)
                .expect("get"),
            None
        );

        let zero_budget = ShardedThumbStore::new(dir.path().join("zero"), 0);
        zero_budget
            .put_thumb(ItemId(2), ThumbTier::T2Preview, b"x")
            .expect("put zero budget");
        assert_eq!(zero_budget.t2_used_bytes().expect("used"), 0);
    }

    #[test]
    fn t2_ignores_unsynced_tier_bytes_and_tolerates_missing_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_root = dir.path().join("not-created-yet");
        let store = ShardedThumbStore::new(&missing_root, 512);
        assert_eq!(store.t2_used_bytes().expect("used"), 0);
        assert_eq!(
            store.get_thumb(ItemId(3), ThumbTier::T1Grid).expect("get"),
            None
        );
        store
            .delete_thumbs(ItemId(3))
            .expect("delete on empty root");

        store
            .put_thumb(ItemId(3), ThumbTier::T1Grid, &[1_u8; 4096])
            .expect("put t1");
        assert_eq!(store.t2_used_bytes().expect("used"), 0);
        assert!(missing_root.join(T1_DIR).is_dir());
    }

    #[test]
    fn independent_stores_on_one_root_share_eviction_safety() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("cache");
        fs::create_dir_all(&real).expect("create cache root");

        #[cfg(unix)]
        let alias = {
            let alias = dir.path().join("cache-alias");
            std::os::unix::fs::symlink(&real, &alias).expect("symlink cache root");
            alias
        };
        #[cfg(not(unix))]
        let alias = real.clone();

        let roots = [real.clone(), alias];
        let workers: Vec<_> = (0..2_u32)
            .map(|worker| {
                let root = roots[worker as usize].clone();
                std::thread::spawn(move || {
                    let store = ShardedThumbStore::new(root, 300);
                    for slot in 0..20_u32 {
                        let item_id = ItemId(worker * 50 + slot);
                        store
                            .put_thumb(item_id, ThumbTier::T2Preview, &[worker as u8; 50])
                            .expect("put from independent store");
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("worker thread");
        }
        let store = ShardedThumbStore::new(&real, 300);
        assert!(store.t2_used_bytes().expect("used") <= 300);
    }

    #[test]
    fn lock_keys_normalize_symlinked_and_missing_roots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("cache");
        fs::create_dir_all(&real).expect("create cache root");

        assert!(Arc::ptr_eq(&t2_lock_for(&real), &t2_lock_for(&real)));

        let missing = real.join("not/created/yet");
        assert!(Arc::ptr_eq(&t2_lock_for(&missing), &t2_lock_for(&missing)));

        let plain = real.join("cache");
        let dotdot = real.join("missing/../cache");
        assert!(!real.join("missing").exists());
        assert!(
            Arc::ptr_eq(&t2_lock_for(&plain), &t2_lock_for(&dotdot)),
            "dotdot under a missing directory must normalize to the same lock"
        );
        let nested_dotdot = real.join("a/b/../../cache");
        assert!(Arc::ptr_eq(
            &t2_lock_for(&plain),
            &t2_lock_for(&nested_dotdot)
        ));
        assert!(!real.join("a").exists());
        assert!(!Arc::ptr_eq(&t2_lock_for(&real), &t2_lock_for(&plain)));

        let relative_missing = Path::new("phoenix-lock-key-does-not-exist");
        let from_cwd = std::env::current_dir()
            .expect("cwd")
            .canonicalize()
            .expect("canonical cwd")
            .join("phoenix-lock-key-does-not-exist");
        assert_eq!(normalized_root(relative_missing), from_cwd);

        #[cfg(unix)]
        {
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink(&real, &alias).expect("symlink");
            assert!(
                Arc::ptr_eq(&t2_lock_for(&real), &t2_lock_for(&alias)),
                "symlinked spellings must share one lock"
            );
            assert!(Arc::ptr_eq(
                &t2_lock_for(&missing),
                &t2_lock_for(&alias.join("not/created/yet"))
            ));

            let nested = dir.path().join("real/sub");
            fs::create_dir_all(&nested).expect("create nested dir");
            let target = dir.path().join("real/cache");
            fs::create_dir_all(&target).expect("create target");
            let nested_link = dir.path().join("nested-link");
            std::os::unix::fs::symlink(&nested, &nested_link).expect("symlink nested");

            let via_link = nested_link.join("../cache");
            assert!(
                Arc::ptr_eq(&t2_lock_for(&target), &t2_lock_for(&via_link)),
                "symlink followed by dotdot must key on the OS-resolved directory"
            );
            let target_missing = dir.path().join("real/absent/cache");
            let via_link_missing = nested_link.join("../absent/cache");
            assert!(
                Arc::ptr_eq(
                    &t2_lock_for(&target_missing),
                    &t2_lock_for(&via_link_missing)
                ),
                "symlink plus dotdot plus missing suffix must still resolve"
            );

            let elsewhere = dir.path().join("elsewhere");
            fs::create_dir_all(&elsewhere).expect("create elsewhere");
            let link = dir.path().join("thumbs");
            std::os::unix::fs::symlink(&elsewhere, &link).expect("symlink thumbs");
            let through_missing_dotdot = dir.path().join("newdir/../thumbs");
            assert!(!dir.path().join("newdir").exists());
            assert!(
                Arc::ptr_eq(
                    &t2_lock_for(&elsewhere),
                    &t2_lock_for(&through_missing_dotdot)
                ),
                "an existing symlink after a missing dotdot must resolve"
            );
        }
    }

    #[test]
    fn t2_reads_refresh_lru_recency() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ShardedThumbStore::new(dir.path(), 250);
        let (a, b, c) = (ItemId(1), ItemId(2), ItemId(3));

        store
            .put_thumb(a, ThumbTier::T2Preview, &[1_u8; 100])
            .expect("put a");
        sleep(Duration::from_millis(25));
        store
            .put_thumb(b, ThumbTier::T2Preview, &[2_u8; 100])
            .expect("put b");
        sleep(Duration::from_millis(25));
        assert_eq!(
            store.get_thumb(a, ThumbTier::T2Preview).expect("read a"),
            Some(vec![1_u8; 100])
        );
        sleep(Duration::from_millis(25));
        store
            .put_thumb(c, ThumbTier::T2Preview, &[3_u8; 100])
            .expect("put c");

        assert_eq!(store.t2_used_bytes().expect("used"), 200);
        assert!(
            store
                .get_thumb(a, ThumbTier::T2Preview)
                .expect("a survives")
                .is_some(),
            "a read must refresh recency"
        );
        assert!(
            store
                .get_thumb(b, ThumbTier::T2Preview)
                .expect("b evicted")
                .is_none(),
            "the least recently used entry is evicted"
        );
        assert!(
            store
                .get_thumb(c, ThumbTier::T2Preview)
                .expect("c cached")
                .is_some()
        );
    }

    #[test]
    fn concurrent_t2_writes_keep_the_budget_and_do_not_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(ShardedThumbStore::new(dir.path(), 500));
        let workers: Vec<_> = (0..4_u32)
            .map(|worker| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    for slot in 0..25_u32 {
                        let item_id = ItemId(worker * 100 + slot);
                        store
                            .put_thumb(item_id, ThumbTier::T2Preview, &[worker as u8; 40])
                            .expect("concurrent put");
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("worker thread");
        }
        assert!(store.t2_used_bytes().expect("used") <= 500);
    }

    #[test]
    fn placeholder_round_trips_luminance_at_arbitrary_sizes() {
        let red = solid_rgba(12, 8, [255, 0, 0, 255]);
        let packed = encode_placeholder(&red, 12, 8).expect("encode red");
        assert_eq!(packed.len(), T0_PLACEHOLDER_BYTES);
        assert_eq!(packed[0], PLACEHOLDER_VERSION, "payload is versioned");
        for luma in &packed[1..] {
            assert!((75..=77).contains(luma), "red luma {luma}");
        }

        let half = solid_rgba(3, 50, [0, 0, 255, 255]);
        let packed_blue = encode_placeholder(&half, 3, 50).expect("encode blue");
        assert!(
            packed_blue[1..]
                .iter()
                .all(|&luma| (28..=30).contains(&luma))
        );

        let rgba = decode_placeholder(&packed, 40, 40).expect("decode");
        assert_eq!(rgba.len(), 40 * 40 * 4);
        assert!(rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        assert!(
            rgba.as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] == px[1] && px[1] == px[2])
        );

        let gradient: Vec<u8> = (0..64_u32 * 64)
            .flat_map(|i| {
                let luma = (i % 64) as u8 * 4;
                [luma, luma, luma, 255]
            })
            .collect();
        let packed_gradient = encode_placeholder(&gradient, 64, 64).expect("encode gradient");
        let stretched = decode_placeholder(&packed_gradient, 256, 256).expect("decode gradient");
        let left = &stretched[..4];
        let right = &stretched[stretched.len() - 4..];
        assert!(
            left[0] < right[0],
            "placeholder keeps left-to-right gradient"
        );
    }

    #[test]
    fn placeholder_rejects_bad_input() {
        assert!(matches!(
            encode_placeholder(&[0_u8; 7], 2, 2),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            encode_placeholder(&[], 0, 4),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            decode_placeholder(&[0_u8; 24], 8, 8),
            Err(PhoenixError::InvalidInput(_))
        ));
        assert!(matches!(
            decode_placeholder(&[0_u8; 25], 0, 8),
            Err(PhoenixError::InvalidInput(_))
        ));

        let mut foreign = encode_placeholder(&solid_rgba(4, 4, [9, 9, 9, 255]), 4, 4)
            .expect("encode")
            .to_vec();
        foreign[0] = PLACEHOLDER_VERSION + 1;
        assert!(matches!(
            decode_placeholder(&foreign, 8, 8),
            Err(PhoenixError::InvalidInput(_))
        ));
    }
}
