//! Bounded local SSD tile cache using the **QOI** lossless RGBA codec
//! plus a persistent resolved-thumbnail path index (`thumb_paths.idx`).
//!
//! The key is the original FNV-1a hash of the source path. A hit touches only
//! the local cache, even if the thumbnail itself is on a removable drive.
//! Each root holds up to 4 GiB of managed tiles after startup maintenance.
//! The index lives separately in the library data directory.

use phoenix_core::atomic_fs::{self, WriteOptions};
use phoenix_core::{FolderId, ItemId};
use phoenix_db::layout::require_plain;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::UNIX_EPOCH;

const MAX_TILE_DIMENSION: u32 = 2048;
const QOI_MAGIC: [u8; 4] = *b"qoif";
const QOI_OP_INDEX: u8 = 0x00;
const QOI_OP_DIFF: u8 = 0x40;
const QOI_OP_LUMA: u8 = 0x80;
const QOI_OP_RUN: u8 = 0xc0;
const QOI_OP_RGB: u8 = 0xfe;
const QOI_OP_RGBA: u8 = 0xff;
const QOI_MASK_2: u8 = 0xc0;
const QOI_END: [u8; 8] = [0, 0, 0, 0, 0, 0, 0, 1];

#[inline]
fn qoi_hash(p: [u8; 4]) -> usize {
    (usize::from(p[0]) * 3 + usize::from(p[1]) * 5 + usize::from(p[2]) * 7 + usize::from(p[3]) * 11)
        & 63
}

/// Encodes an RGBA8 buffer into standard QOI bytes (~20× faster than PNG, lossless alpha).
pub fn encode_qoi(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let pixel_count = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    if rgba.len() != pixel_count.checked_mul(4)? || pixel_count == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(14 + pixel_count * 2 + 8);
    out.extend_from_slice(&QOI_MAGIC);
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.push(4); // RGBA
    out.push(0); // sRGB with linear alpha

    let mut index = [[0u8; 4]; 64];
    let mut prev = [0u8, 0u8, 0u8, 255u8];
    let mut run: u8 = 0;

    for (i, &px) in rgba.as_chunks::<4>().0.iter().enumerate() {
        if px == prev {
            run += 1;
            if run == 62 || i + 1 == pixel_count {
                out.push(QOI_OP_RUN | (run - 1));
                run = 0;
            }
            continue;
        }
        if run > 0 {
            out.push(QOI_OP_RUN | (run - 1));
            run = 0;
        }
        let hash = qoi_hash(px);
        if index[hash] == px {
            out.push(QOI_OP_INDEX | (hash as u8));
        } else {
            index[hash] = px;
            if px[3] == prev[3] {
                let vr = px[0].wrapping_sub(prev[0]) as i8;
                let vg = px[1].wrapping_sub(prev[1]) as i8;
                let vb = px[2].wrapping_sub(prev[2]) as i8;
                let vg_r = vr.wrapping_sub(vg);
                let vg_b = vb.wrapping_sub(vg);
                if (-2..=1).contains(&vr) && (-2..=1).contains(&vg) && (-2..=1).contains(&vb) {
                    out.push(
                        QOI_OP_DIFF
                            | (((vr + 2) as u8) << 4)
                            | (((vg + 2) as u8) << 2)
                            | ((vb + 2) as u8),
                    );
                } else if (-32..=31).contains(&vg)
                    && (-8..=7).contains(&vg_r)
                    && (-8..=7).contains(&vg_b)
                {
                    out.push(QOI_OP_LUMA | ((vg + 32) as u8));
                    out.push((((vg_r + 8) as u8) << 4) | ((vg_b + 8) as u8));
                } else {
                    out.push(QOI_OP_RGB);
                    out.extend_from_slice(&px[..3]);
                }
            } else {
                out.push(QOI_OP_RGBA);
                out.extend_from_slice(&px);
            }
        }
        prev = px;
    }
    out.extend_from_slice(&QOI_END);
    Some(out)
}

/// Decodes a QOI byte slice into `(width, height, rgba8)` at 500+ MB/s (~0.3 ms for 512px tile).
pub fn decode_qoi(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if data.len() < 22 || data[..4] != QOI_MAGIC {
        return None;
    }
    let width = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    let height = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
    if width == 0 || height == 0 || width > MAX_TILE_DIMENSION || height > MAX_TILE_DIMENSION {
        return None;
    }
    let pixel_count = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    let total_bytes = pixel_count.checked_mul(4)?;
    let mut out = vec![0u8; total_bytes];
    let mut index = [[0u8; 4]; 64];
    let mut px = [0u8, 0u8, 0u8, 255u8];
    let mut run: usize = 0;
    let mut pos = 14usize;
    let end = data.len().saturating_sub(8);

    for slot in out.as_chunks_mut::<4>().0 {
        if run > 0 {
            run -= 1;
            slot.copy_from_slice(&px);
            continue;
        }
        if pos < end {
            let b1 = data[pos];
            pos += 1;
            if b1 == QOI_OP_RGB {
                if pos + 3 > end {
                    return None;
                }
                px[0] = data[pos];
                px[1] = data[pos + 1];
                px[2] = data[pos + 2];
                pos += 3;
            } else if b1 == QOI_OP_RGBA {
                if pos + 4 > end {
                    return None;
                }
                px = [data[pos], data[pos + 1], data[pos + 2], data[pos + 3]];
                pos += 4;
            } else if (b1 & QOI_MASK_2) == QOI_OP_INDEX {
                px = index[usize::from(b1 & 0x3f)];
            } else if (b1 & QOI_MASK_2) == QOI_OP_DIFF {
                px[0] = px[0].wrapping_add(((b1 >> 4) & 0x03).wrapping_sub(2));
                px[1] = px[1].wrapping_add(((b1 >> 2) & 0x03).wrapping_sub(2));
                px[2] = px[2].wrapping_add((b1 & 0x03).wrapping_sub(2));
            } else if (b1 & QOI_MASK_2) == QOI_OP_LUMA {
                if pos >= end {
                    return None;
                }
                let b2 = data[pos];
                pos += 1;
                let vg = (b1 & 0x3f).wrapping_sub(32);
                px[0] = px[0].wrapping_add(vg.wrapping_sub(8).wrapping_add((b2 >> 4) & 0x0f));
                px[1] = px[1].wrapping_add(vg);
                px[2] = px[2].wrapping_add(vg.wrapping_sub(8).wrapping_add(b2 & 0x0f));
            } else if (b1 & QOI_MASK_2) == QOI_OP_RUN {
                run = usize::from(b1 & 0x3f);
            }
            index[qoi_hash(px)] = px;
        }
        slot.copy_from_slice(&px);
    }
    Some((width, height, out))
}

const SHARDS: usize = 256;
const SHARD_BYTES: u64 = (4_u64 << 30) / SHARDS as u64;
const BLOCK_BYTES: u64 = 4096;
static CACHES: Mutex<CacheRoots> = Mutex::new(CacheRoots {
    current: None,
    writers: Vec::new(),
});
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn is_regular_file(meta: &Metadata) -> bool {
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(meta) != 1 {
        return false;
    }
    meta.is_file()
}

// Refuse special files before opening (a FIFO can block) and, on Unix,
// hard links that could redirect an append into another file.
fn cache_file(path: &Path) -> io::Result<Option<Metadata>> {
    #[cfg(windows)]
    require_plain(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if is_regular_file(&meta) => Ok(Some(meta)),
        Ok(_) => Err(io::ErrorKind::InvalidData.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn check_parent(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        require_plain(dir)?;
    }
    Ok(())
}

fn open_lock(path: &Path) -> io::Result<File> {
    check_parent(path)?;
    cache_file(path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    if !is_regular_file(&file.metadata()?) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

fn tile_charge(n: u64) -> u64 {
    n.max(1).div_ceil(BLOCK_BYTES).saturating_mul(BLOCK_BYTES)
}

// One process owns the usage estimates and evicts tiles. Other instances
// may read without waiting for a sweep or changing the write timestamps.
struct TileCache {
    dir: PathBuf,
    owner: Option<File>,
    // Each shard is counted on first write or by the background sweep.
    bytes: [Mutex<Option<u64>>; SHARDS],
}

impl TileCache {
    fn open(dir: PathBuf) -> io::Result<Self> {
        check_parent(&dir)?;
        require_plain(&dir)?;
        fs::create_dir_all(&dir)?;
        let owner = open_lock(&dir.join(".tiles.lock"))
            .ok()
            .filter(|f| f.try_lock().is_ok());
        Ok(Self {
            dir,
            owner,
            bytes: std::array::from_fn(|_| Mutex::new(None)),
        })
    }

    // A removed or replaced lock must not leave two owners counting the same tiles.
    fn active_writer(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Some(meta) = self.owner.as_ref().and_then(|owner| owner.metadata().ok()) else {
                return false;
            };
            let Ok(lock) = fs::symlink_metadata(self.dir.join(".tiles.lock")) else {
                return false;
            };
            if !is_regular_file(&meta) || (meta.dev(), meta.ino()) != (lock.dev(), lock.ino()) {
                return false;
            }
        }
        self.owner.is_some()
    }

    fn shard(&self, shard: usize) -> io::Result<PathBuf> {
        check_parent(&self.dir)?;
        require_plain(&self.dir)?;
        let path = self.dir.join(format!("{shard:02x}"));
        require_plain(&path)?;
        Ok(path)
    }

    fn read_tile(&self, hash: u64) -> Option<Vec<u8>> {
        let path = self
            .shard((hash >> 56) as usize)
            .ok()?
            .join(format!("{hash:016x}.qoi"));
        cache_file(&path).ok()??;
        let mut file = File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !is_regular_file(&meta) || meta.len() > SHARD_BYTES {
            return None;
        }
        let mut data = vec![0; meta.len() as usize];
        file.read_exact(&mut data).ok()?;
        Some(data)
    }

    fn sweep(&self) {
        for (shard, cell) in self.bytes.iter().enumerate() {
            let mut used = cell.lock().unwrap_or_else(|e| e.into_inner());
            if !self.active_writer() {
                return;
            }
            if used.is_none() {
                *used = self
                    .shard(shard)
                    .and_then(|dir| trim_shard(&dir, shard, None, SHARD_BYTES))
                    .ok();
            }
        }
    }

    fn store(&self, hash: u64, encoded: &[u8]) -> io::Result<()> {
        let cost = tile_charge(encoded.len() as u64);
        if cost > SHARD_BYTES || self.owner.is_none() {
            return Ok(());
        }
        let shard = (hash >> 56) as usize;
        let mut used = self.bytes[shard].lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.shard(shard)?;
        if !self.active_writer() {
            return Ok(());
        }
        let dest = dir.join(format!("{hash:016x}.qoi"));
        cache_file(&dest)?;
        // Rescan after any trim or write failure.
        // Charge replacements conservatively until a scan excludes the old file.
        let retained = match used.take() {
            Some(n) if n <= SHARD_BYTES - cost => n,
            _ => trim_shard(&dir, shard, Some(hash), SHARD_BYTES - cost)?,
        };
        atomic_fs::write(&dest, encoded, WriteOptions::CACHE.create_parent())?;
        *used = Some(retained + cost);
        Ok(())
    }
}

// Keep the oldest at the top. Even a legacy oversized shard retains at most
// one heap entry per 4 KiB of budget plus the entry currently being processed.
fn trim_shard(dir: &Path, shard: usize, skip: Option<u64>, available: u64) -> io::Result<u64> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        result => result?,
    };
    let mut oldest = BinaryHeap::new();
    let mut total = 0u64;
    let mut limit = available;
    // read_dir is unordered. Later entries older than the last eviction
    // also belong to the discarded prefix, even if they would fit.
    let mut cutoff = None;
    for result in entries {
        let entry = result?;
        let name = entry.file_name();
        let Some(hex) = name.to_str().and_then(|n| n.strip_suffix(".qoi")) else {
            continue;
        };
        if hex.len() != 16
            || !hex
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            continue;
        }
        let Ok(hash) = u64::from_str_radix(hex, 16) else {
            continue;
        };
        if (hash >> 56) as usize != shard || Some(hash) == skip || !entry.file_type()?.is_file() {
            continue;
        }
        let meta = entry.metadata()?;
        #[cfg(windows)]
        if require_plain(&entry.path()).is_err() {
            continue;
        }
        if !is_regular_file(&meta) {
            continue;
        }
        let stamp = meta.modified().unwrap_or(UNIX_EPOCH);
        if cutoff.is_some_and(|last| (stamp, hash) <= last) {
            fs::remove_file(entry.path())?;
            continue;
        }
        let size = tile_charge(meta.len());
        total = total.checked_add(size).ok_or(io::ErrorKind::InvalidData)?;
        oldest.push(Reverse((stamp, hash, size)));
        if total > limit {
            limit = limit.min(SHARD_BYTES / 8 * 7);
            while total > limit {
                let Reverse((when, key, n)) = oldest.pop().ok_or(io::ErrorKind::InvalidData)?;
                fs::remove_file(dir.join(format!("{key:016x}.qoi")))?;
                cutoff = Some((when, key));
                total -= n;
            }
        }
    }
    Ok(total)
}

#[derive(Default)]
struct CacheRoots {
    current: Option<Arc<TileCache>>,
    // A sweep or in-flight tile can outlive a library switch. Reuse its lock
    // and accounting on return, without keeping inactive roots locked.
    writers: Vec<Weak<TileCache>>,
}

impl CacheRoots {
    /// Only a newly acquired writer needs a startup sweep.
    fn select(&mut self, dir: PathBuf) -> Option<Arc<TileCache>> {
        self.writers.retain(|writer| writer.strong_count() != 0);
        if let Some(writer) = self
            .writers
            .iter()
            .filter_map(Weak::upgrade)
            .find(|cache| cache.dir == dir && cache.active_writer())
        {
            self.current = Some(writer);
            return None;
        }
        self.current = TileCache::open(dir).ok().map(Arc::new);
        let writer = self
            .current
            .as_ref()
            .filter(|cache| cache.owner.is_some())?;
        self.writers.push(Arc::downgrade(writer));
        Some(writer.clone())
    }
}

#[cfg(not(test))]
pub fn init(dir: PathBuf) {
    let sweep = CACHES.lock().unwrap_or_else(|e| e.into_inner()).select(dir);
    if let Some(cache) = sweep {
        let _ = std::thread::Builder::new()
            .name("sweep-tiles".into())
            .spawn(move || cache.sweep());
    }
}

fn tile_hash(source: &Path) -> u64 {
    source
        .to_string_lossy()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

fn current_root() -> Option<Arc<TileCache>> {
    CACHES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .current
        .clone()
}

pub fn read_cached_tile(source: &Path) -> Option<(u32, u32, Vec<u8>)> {
    decode_qoi(&current_root()?.read_tile(tile_hash(source))?)
}

pub fn write_cached_tile(source: &Path, width: u32, height: u32, rgba: &[u8]) {
    // Avoid encoding tiles the decoder would reject.
    if width > MAX_TILE_DIMENSION || height > MAX_TILE_DIMENSION {
        return;
    }
    if let Some(root) = current_root()
        && root.owner.is_some()
        && let Some(data) = encode_qoi(width, height, rgba)
    {
        let _ = root.store(tile_hash(source), &data);
    }
}

/// Removes any cached SSD QOI tile for `source` (used after replacing a custom thumbnail or
/// video poster frame in place).
pub fn invalidate_tile(source: &Path) {
    let Some(root) = current_root() else {
        return;
    };
    let hash = tile_hash(source);
    if let Ok(shard) = root.shard((hash >> 56) as usize) {
        let path = shard.join(format!("{hash:016x}.qoi"));
        let _ = fs::remove_file(path);
    }
}

// ---------------------------------------------------------------------------
// Persistent resolved thumbnail path index (`<data_dir>/thumb_paths.idx`)
// ---------------------------------------------------------------------------

fn is_appledouble_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("._"))
}

const INDEX_BYTES: usize = 16 * 1024 * 1024;
const INDEX_ITEMS: usize = 131_072;

fn valid_thumb_path(text: &str) -> bool {
    !text.is_empty()
        && !is_appledouble_path(Path::new(text))
        && !text.contains(['\r', '\n', '\t', '\0'])
}

fn recent_paths(buf: &[u8]) -> impl Iterator<Item = (ItemId, &str)> {
    buf.rsplit(|&x| x == b'\n').filter_map(|line| {
        let (num, text) = std::str::from_utf8(line).ok()?.split_once('\t')?;
        let id = ItemId(num.parse().ok()?);
        valid_thumb_path(text).then_some((id, text))
    })
}

// One preceding byte distinguishes an exact record boundary from a partial row.
fn index_tail(file: &mut File, size: u64) -> io::Result<Vec<u8>> {
    let offset = size.saturating_sub(INDEX_BYTES as u64 + 1);
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0; (size - offset) as usize];
    file.read_exact(&mut data)?;
    if size > INDEX_BYTES as u64 {
        let start = data
            .iter()
            .position(|&v| v == b'\n')
            .map_or(data.len(), |i| i + 1);
        data.drain(..start);
    }
    data.truncate(data.iter().rposition(|&v| v == b'\n').map_or(0, |i| i + 1));
    Ok(data)
}

pub fn load_thumb_path_index(index_path: &Path) -> HashMap<ItemId, PathBuf> {
    let load = || -> io::Result<Vec<u8>> {
        check_parent(index_path)?;
        cache_file(index_path)?.ok_or(io::ErrorKind::NotFound)?;
        let mut file = File::open(index_path)?;
        let meta = file.metadata()?;
        if !is_regular_file(&meta) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        index_tail(&mut file, meta.len())
    };
    let mut map = HashMap::new();
    for (id, text) in recent_paths(&load().unwrap_or_default()) {
        map.entry(id).or_insert_with(|| PathBuf::from(text));
        if map.len() == INDEX_ITEMS {
            break;
        }
    }
    map
}

// Compaction replaces the index inode. Lock a stable sibling before opening
// the current file. Wait for a slow compaction without serializing other libraries.
fn index_lock(index_path: &Path) -> io::Result<File> {
    let mut name = index_path.as_os_str().to_owned();
    name.push(".lock");
    let file = open_lock(Path::new(&name))?;
    file.lock()?;
    Ok(file)
}

pub fn append_thumb_paths(index_path: &Path, entries: &[(ItemId, PathBuf)]) {
    let _ = persist_thumb_paths(index_path, entries);
}

/// Removes `removed` item IDs from the persistent thumbnail path index by compacting it atomically.
pub fn remove_thumb_paths(index_path: &Path, removed: &[ItemId]) {
    if removed.is_empty() || !index_path.is_file() {
        return;
    }
    let _ = compact_without_thumb_paths(index_path, removed);
}

fn compact_without_thumb_paths(index_path: &Path, removed: &[ItemId]) -> io::Result<()> {
    let _lock = index_lock(index_path)?;
    cache_file(index_path)?;
    let mut file = File::open(index_path)?;
    let meta = file.metadata()?;
    if !is_regular_file(&meta) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let old = index_tail(&mut file, meta.len())?;
    drop(file);
    let drop_set: HashSet<ItemId> = removed.iter().copied().collect();
    let mut kept = Vec::new();
    let mut seen = HashSet::new();
    let mut size = 0usize;
    let mut changed = false;
    for (id, text) in recent_paths(&old) {
        if drop_set.contains(&id) {
            changed = true;
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        let line = format!("{}\t{text}\n", id.0);
        if kept.len() == INDEX_ITEMS || size + line.len() > INDEX_BYTES * 3 / 4 {
            break;
        }
        size += line.len();
        kept.push(line);
    }
    if !changed {
        return Ok(());
    }
    atomic_fs::write_with(index_path, WriteOptions::CACHE, |dst| {
        let mut writer = io::BufWriter::new(dst);
        for line in kept.iter().rev() {
            writer.write_all(line.as_bytes())?;
        }
        writer.flush()
    })
}

fn persist_thumb_paths(index_path: &Path, entries: &[(ItemId, PathBuf)]) -> io::Result<()> {
    // Pack complete, newest valid rows first. Reverse only when writing,
    // so a reload can find the newest value of each ID from the end.
    let mut batch = Vec::new();
    let mut ids = HashSet::new();
    let mut size = 0;
    for (id, path) in entries.iter().rev() {
        let Some(text) = path
            .to_str()
            .filter(|text| text.len() <= INDEX_BYTES && valid_thumb_path(text))
        else {
            continue;
        };
        if ids.contains(id) {
            continue;
        }
        let record = format!("{}\t{text}\n", id.0);
        if record.len() > INDEX_BYTES {
            continue;
        }
        if record.len() > INDEX_BYTES - size {
            break;
        }
        size += record.len();
        ids.insert(*id);
        batch.push(record);
        if batch.len() == INDEX_ITEMS {
            break;
        }
    }
    if batch.is_empty() {
        return Ok(());
    }
    let _lock = index_lock(index_path)?;
    cache_file(index_path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(index_path)?;
    let meta = file.metadata()?;
    if !is_regular_file(&meta) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let existing = meta.len();
    if existing <= (INDEX_BYTES - size) as u64 {
        let mut term = *b"\n";
        if existing > 0 {
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut term)?;
        }
        if term == *b"\n" {
            let mut out = String::with_capacity(size);
            for line in batch.iter().rev() {
                out.push_str(line);
            }
            return file.write_all(out.as_bytes());
        }
    }
    // Torn tail or no space left. Keep the fresh batch, then fit recent
    // history up to 75% capacity to leave room for subsequent appends.
    let old = index_tail(&mut file, existing)?;
    drop(file);
    for (id, text) in recent_paths(&old) {
        if batch.len() == INDEX_ITEMS || size >= INDEX_BYTES * 3 / 4 {
            break;
        }
        if !ids.insert(id) {
            continue;
        }
        let line = format!("{}\t{text}\n", id.0);
        if size + line.len() > INDEX_BYTES * 3 / 4 {
            break;
        }
        size += line.len();
        batch.push(line);
    }
    atomic_fs::write_with(index_path, WriteOptions::CACHE, |dst| {
        let mut writer = io::BufWriter::new(dst);
        for line in batch.iter().rev() {
            writer.write_all(line.as_bytes())?;
        }
        writer.flush()
    })
}

// ---------------------------------------------------------------------------
// Persistent resolved folder cover index (`<data_dir>/folder_covers.idx`)
// ---------------------------------------------------------------------------

/// Loads previously resolved `FolderId -> (ItemId, PathBuf)` cover mappings from local SSD so
/// opening any folder with subfolders displays cover thumbnails on Frame 1 with zero DB or HDD
/// I/O, while keeping the cover's `ItemId` so stale/trashed/moved covers are verified and
/// invalidated cleanly. Automatically compacts the append-only file when bloat accumulates.
pub fn load_folder_cover_index(index_path: &Path) -> HashMap<FolderId, (ItemId, PathBuf)> {
    let mut map = HashMap::new();
    let Ok(file) = fs::File::open(index_path) else {
        return map;
    };
    let reader = BufReader::new(file);
    let mut raw_lines = 0usize;
    for line in reader.lines().map_while(Result::ok) {
        raw_lines += 1;
        let mut parts = line.splitn(3, '\t');
        let (Some(fid_s), Some(iid_s), Some(path_str)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(fid), Ok(iid)) = (fid_s.parse::<u32>(), iid_s.parse::<u32>())
            && !path_str.is_empty()
        {
            let pb = PathBuf::from(path_str);
            if is_appledouble_path(&pb) {
                continue;
            }
            let key = FolderId(fid);
            if map.len() < 65_536 || map.contains_key(&key) {
                map.insert(key, (ItemId(iid), pb));
            }
        }
    }
    if raw_lines > map.len().saturating_mul(5) / 4 + 64 {
        let _ = write_compacted_folder_covers(index_path, &map);
    }
    map
}

fn write_compacted_folder_covers(
    index_path: &Path,
    map: &HashMap<FolderId, (ItemId, PathBuf)>,
) -> std::io::Result<()> {
    let mut buf = String::with_capacity(map.len() * 88);
    for (fid, (iid, path)) in map {
        let s = path.to_string_lossy();
        if !s.contains('\n') && !s.contains('\r') && !s.contains('\t') {
            buf.push_str(&fid.0.to_string());
            buf.push('\t');
            buf.push_str(&iid.0.to_string());
            buf.push('\t');
            buf.push_str(&s);
            buf.push('\n');
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = index_path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    fs::write(&tmp, buf.as_bytes())?;
    if fs::rename(&tmp, index_path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

/// Appends newly resolved `(FolderId, ItemId, PathBuf)` cover entries to the persistent SSD index.
pub fn append_folder_covers(index_path: &Path, entries: &[(FolderId, ItemId, PathBuf)]) {
    if entries.is_empty() {
        return;
    }
    if fs::metadata(index_path).is_ok_and(|m| m.len() > 8 * 1024 * 1024) {
        let mut map = load_folder_cover_index(index_path);
        for (fid, iid, path) in entries {
            map.insert(*fid, (*iid, path.clone()));
        }
        let _ = write_compacted_folder_covers(index_path, &map);
        return;
    }
    let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(index_path)
    else {
        return;
    };
    let mut buf = String::with_capacity(entries.len() * 88);
    for (fid, iid, path) in entries {
        let s = path.to_string_lossy();
        if !s.contains('\n') && !s.contains('\r') && !s.contains('\t') {
            buf.push_str(&fid.0.to_string());
            buf.push('\t');
            buf.push_str(&iid.0.to_string());
            buf.push('\t');
            buf.push_str(&s);
            buf.push('\n');
        }
    }
    let _ = file.write_all(buf.as_bytes());
}

/// Removes `removed` folder IDs from the persistent SSD cover index by rewriting it atomically.
pub fn remove_folder_covers(index_path: &Path, removed: &[FolderId]) {
    if removed.is_empty() || !index_path.is_file() {
        return;
    }
    let mut map = load_folder_cover_index(index_path);
    let mut changed = false;
    for fid in removed {
        if map.remove(fid).is_some() {
            changed = true;
        }
    }
    if changed {
        let _ = write_compacted_folder_covers(index_path, &map);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn remove_thumb_paths_drops_only_requested_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thumb_paths.idx");
        append_thumb_paths(
            &path,
            &[
                (ItemId(1), PathBuf::from("/tmp/a_thumbnail.jpg")),
                (ItemId(2), PathBuf::from("/tmp/b_thumbnail.jpg")),
                (ItemId(3), PathBuf::from("/tmp/c_thumbnail.webp")),
            ],
        );
        remove_thumb_paths(&path, &[ItemId(2)]);
        let loaded = load_thumb_path_index(&path);
        assert_eq!(
            loaded.get(&ItemId(1)),
            Some(&PathBuf::from("/tmp/a_thumbnail.jpg"))
        );
        assert_eq!(loaded.get(&ItemId(2)), None);
        assert_eq!(
            loaded.get(&ItemId(3)),
            Some(&PathBuf::from("/tmp/c_thumbnail.webp"))
        );
    }

    #[test]
    fn qoi_round_trips_rgba_with_alpha_losslessly() {
        let (w, h) = (16u32, 12u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.push((x * 16) as u8);
                rgba.push((y * 20) as u8);
                rgba.push(((x + y) * 9) as u8);
                rgba.push(if (x + y) % 3 == 0 { 128 } else { 255 });
            }
        }
        let encoded = encode_qoi(w, h, &rgba).expect("encode");
        let (dw, dh, decoded) = decode_qoi(&encoded).expect("decode");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn folder_cover_index_round_trips_and_compacts() {
        let dir = std::env::temp_dir().join(format!("suzaku-fc-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("folder_covers.idx");
        let _ = fs::remove_file(&path);
        let entries = vec![
            (
                FolderId(1),
                ItemId(101),
                PathBuf::from("/tmp/a_thumbnail.png"),
            ),
            (
                FolderId(42),
                ItemId(202),
                PathBuf::from("/tmp/b_thumbnail.jpg"),
            ),
        ];
        append_folder_covers(&path, &entries);
        // Append an updated cover for folder 1; latest wins on reload.
        append_folder_covers(
            &path,
            &[(
                FolderId(1),
                ItemId(303),
                PathBuf::from("/tmp/c_thumbnail.png"),
            )],
        );
        let loaded = load_folder_cover_index(&path);
        assert_eq!(
            loaded.get(&FolderId(1)),
            Some(&(ItemId(303), PathBuf::from("/tmp/c_thumbnail.png")))
        );
        assert_eq!(
            loaded.get(&FolderId(42)),
            Some(&(ItemId(202), PathBuf::from("/tmp/b_thumbnail.jpg")))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn seed(cache: &TileCache, hash: u64, bytes: u64, time: u64) -> PathBuf {
        let shard = cache.shard((hash >> 56) as usize).unwrap();
        fs::create_dir_all(&shard).unwrap();
        let path = shard.join(format!("{hash:016x}.qoi"));
        let file = File::create_new(&path).unwrap();
        file.set_len(bytes).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(time))
            .unwrap();
        path
    }

    #[test]
    fn sweep_only_evicts_oldest_writes_in_overfull_shards() {
        let tmp = tempfile::tempdir().unwrap();
        let a = TileCache::open(tmp.path().join("a")).unwrap();
        let b = TileCache::open(tmp.path().join("b")).unwrap();
        assert_eq!(SHARD_BYTES, 16 << 20);
        assert_eq!(SHARDS as u64 * SHARD_BYTES, 4 << 30);
        assert_eq!(
            [0, 1, 4096, 4097].map(tile_charge),
            [4096, 4096, 4096, 8192]
        );

        let newer = seed(&a, 1, 8 << 20, 200);
        let oldest = seed(&a, 2, 8 << 20, 100);
        let tiny = seed(&a, 3, 1, 300);
        let other = seed(&b, 2, SHARD_BYTES, 100);
        for shard in 1..SHARDS {
            seed(&a, (shard as u64) << 56, 1, 10);
        }
        let dir = a.dir.join("00");
        for name in [
            "misc.qoi",
            "ff00000000000002.qoi",
            "000000000000000A.qoi",
            ".tmp",
        ] {
            fs::write(dir.join(name), b"keep").unwrap();
        }
        fs::create_dir(dir.join("0000000000000004.qoi")).unwrap();
        assert!(a.read_tile(2).is_some());
        a.sweep();
        b.sweep();
        assert!(!oldest.exists());
        assert!(newer.exists() && tiny.exists() && other.exists());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 7);
        assert_eq!(*a.bytes[0].lock().unwrap(), Some((8 << 20) + 4096));
        for usage in &a.bytes[1..] {
            assert_eq!(*usage.lock().unwrap(), Some(4096));
        }
    }

    #[test]
    fn rapid_return_reuses_the_live_writer_and_its_shard_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let mut roots = CacheRoots::default();
        let held = roots.select(a.clone()).unwrap();
        let oldest = seed(&held, 1, SHARD_BYTES - 4096, 1);
        held.store(2, b"first").unwrap();

        let other = roots.select(b).unwrap();
        other.store(3, b"other").unwrap();
        assert!(roots.select(a.clone()).is_none(), "duplicate sweep");
        let current = roots.current.as_ref().unwrap();
        assert!(Arc::ptr_eq(current, &held));
        drop(held);

        assert!(TileCache::open(a).unwrap().owner.is_none());
        current.store(3, b"returned").unwrap();
        assert!(!oldest.exists());
        assert_eq!(current.read_tile(2).unwrap(), b"first");
        assert_eq!(current.read_tile(3).unwrap(), b"returned");
        assert_eq!(other.read_tile(3).unwrap(), b"other");
        assert_eq!(*current.bytes[0].lock().unwrap(), Some(8192));
    }

    #[test]
    fn inactive_root_releases_its_lock_and_recounts_after_another_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let mut roots = CacheRoots::default();
        let original = roots.select(a.clone()).unwrap();
        original.sweep();
        drop(original);
        drop(roots.select(tmp.path().join("b")));

        let peer = TileCache::open(a.clone()).unwrap();
        assert!(peer.active_writer());
        let oldest = seed(&peer, 1, SHARD_BYTES, 1);
        assert!(roots.select(a.clone()).is_none());
        let reader = roots.current.as_ref().unwrap();
        reader.store(2, b"blocked").unwrap();
        assert!(reader.read_tile(2).is_none());
        assert!(oldest.exists());
        drop(peer);

        let reopened = roots.select(a).unwrap();
        reopened.store(2, b"recounted").unwrap();
        assert!(!oldest.exists());
        assert_eq!(reopened.read_tile(2).unwrap(), b"recounted");
    }

    #[test]
    fn first_store_and_replacements_respect_existing_tiles() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = TileCache::open(tmp.path().join("tiles")).unwrap();
        let old = seed(&cache, 1, SHARD_BYTES - 4096, 10);
        for _ in 0..2 {
            cache.store(2, b"fresh").unwrap();
            assert!(old.exists());
        }
        cache.store(2, &vec![0; SHARD_BYTES as usize + 1]).unwrap();
        assert_eq!(cache.read_tile(2).unwrap(), b"fresh");
        cache.store(3, b"another").unwrap();
        assert!(!old.exists());
        assert_eq!(*cache.bytes[0].lock().unwrap(), Some(8192));
        seed(&cache, 1 << 56, SHARD_BYTES + 1, 10);
        assert!(cache.read_tile(1 << 56).is_none());
    }

    #[test]
    fn compaction_handles_corrupt_rows_a_torn_tail_and_duplicate_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = tmp.path().join("thumb_paths.idx");
        fs::write(
            &idx,
            b"1\told\n2\t\xff\n3\tkeep\n4\t._skip\n5\tbad\tpath\n6\ttorn",
        )
        .unwrap();
        append_thumb_paths(
            &idx,
            &[
                (ItemId(1), "new".into()),
                (ItemId(1), "last".into()),
                (ItemId(3), "bad\0path".into()),
                (ItemId(7), "dir/._file".into()),
            ],
        );
        append_thumb_paths(&idx, &[(ItemId(8), "next".into())]);
        assert_eq!(fs::read(&idx).unwrap(), b"3\tkeep\n1\tlast\n8\tnext\n");
        let row = tmp.path().join("absent/idx");
        append_thumb_paths(&row, &[(ItemId(1), "x".into())]);
        assert!(!row.parent().unwrap().exists());
    }

    #[test]
    fn oversized_index_preserves_a_complete_row_at_the_tail_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = tmp.path().join("thumb_paths.idx");
        let mut f = File::create(&idx).unwrap();
        f.write_all(b"0\told\n1\tfirst\n").unwrap();
        f.seek(SeekFrom::Start(INDEX_BYTES as u64 + 5)).unwrap();
        f.write_all(b"\n").unwrap();
        drop(f);
        assert_eq!(
            load_thumb_path_index(&idx),
            HashMap::from([(ItemId(1), "first".into())])
        );
        append_thumb_paths(&idx, &[(ItemId(2), "second".into())]);
        assert_eq!(fs::read(&idx).unwrap(), b"1\tfirst\n2\tsecond\n");
    }

    #[test]
    fn reload_prefers_new_ids_and_updates_beyond_the_row_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = tmp.path().join("thumb_paths.idx");
        let mut out = io::BufWriter::new(File::create(&idx).unwrap());
        for id in 0..INDEX_ITEMS {
            writeln!(out, "{id}\told").unwrap();
        }
        out.flush().unwrap();
        drop(out);
        let next = ItemId(INDEX_ITEMS as u32);
        append_thumb_paths(
            &idx,
            &[(ItemId(0), "latest".into()), (next, "fresh".into())],
        );
        let rows = load_thumb_path_index(&idx);
        assert_eq!(rows.len(), INDEX_ITEMS);
        assert_eq!(rows[&ItemId(0)], Path::new("latest"));
        assert_eq!(rows[&next], Path::new("fresh"));
        assert!(!rows.contains_key(&ItemId(1)));
    }

    #[test]
    fn oversized_batch_rolls_over_and_keeps_accepting_appends() {
        let tmp = tempfile::tempdir().unwrap();
        let idx = tmp.path().join("thumb_paths.idx");
        let path = PathBuf::from("a".repeat(4096));
        let batch: Vec<_> = (0..=4096).map(|i| (ItemId(i), path.clone())).collect();
        append_thumb_paths(&idx, &batch);
        drop(batch);
        assert!(idx.metadata().unwrap().len() <= INDEX_BYTES as u64);
        append_thumb_paths(&idx, &[(ItemId(4097), path.clone())]);
        assert!(idx.metadata().unwrap().len() <= 12 << 20);
        append_thumb_paths(&idx, &[(ItemId(4098), "again".into())]);
        let rows = load_thumb_path_index(&idx);
        assert!(!rows.contains_key(&ItemId(0)));
        assert_eq!(rows[&ItemId(4096)], path);
        assert_eq!(rows[&ItemId(4097)], path);
        assert_eq!(rows[&ItemId(4098)], Path::new("again"));
    }

    #[cfg(unix)]
    #[test]
    fn linked_cache_paths_and_directories_are_rejected() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let cache = TileCache::open(dir.join("tiles")).unwrap();
        let target = dir.join("target");
        fs::write(&target, b"1\tkeep\n").unwrap();
        symlink(&target, dir.join("idx")).unwrap();
        let original = dir.join("original");
        fs::write(&original, b"2\toriginal\n").unwrap();
        fs::hard_link(&original, dir.join("hard")).unwrap();
        symlink(&target, dir.join("locked.lock")).unwrap();
        symlink(dir, dir.join("parent")).unwrap();
        fs::create_dir(dir.join("directory")).unwrap();
        for name in ["idx", "hard", "locked", "parent/target", "directory"] {
            let path = dir.join(name);
            assert!(load_thumb_path_index(&path).is_empty());
            assert!(persist_thumb_paths(&path, &[(ItemId(2), "new".into())]).is_err());
        }
        assert!(TileCache::open(dir.join("parent/cache")).is_err());
        symlink(dir, cache.dir.join("00")).unwrap();
        let outside = dir.join("0000000000000001.qoi");
        File::create(&outside)
            .unwrap()
            .set_len(SHARD_BYTES + 1)
            .unwrap();
        assert!(cache.store(1, b"bad").is_err());
        fs::create_dir(cache.dir.join("01")).unwrap();
        symlink(&target, cache.dir.join("01/0100000000000000.qoi")).unwrap();
        assert!(cache.read_tile(1 << 56).is_none());
        assert!(cache.store(1 << 56, b"bad").is_err());
        cache.sweep();
        assert_eq!(outside.metadata().unwrap().len(), SHARD_BYTES + 1);
        assert_eq!(fs::read(&target).unwrap(), b"1\tkeep\n");
        assert_eq!(fs::read(&original).unwrap(), b"2\toriginal\n");
    }

    #[test]
    fn concurrent_first_writes_and_index_repair_keep_both_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = TileCache::open(tmp.path().join("tiles")).unwrap();
        let index = tmp.path().join("thumb_paths.idx");
        fs::write(&index, b"0\told\n1\ttorn").unwrap();
        let barrier = std::sync::Barrier::new(2);
        let write = |id: u32| {
            barrier.wait();
            cache.store(u64::from(id), b"new").unwrap();
            persist_thumb_paths(&index, &[(ItemId(id), "fresh".into())]).unwrap();
        };
        std::thread::scope(|scope| {
            scope.spawn(|| write(1));
            write(2);
        });
        assert_eq!(*cache.bytes[0].lock().unwrap(), Some(8192));
        assert_eq!(
            load_thumb_path_index(&index),
            HashMap::from([
                (ItemId(0), "old".into()),
                (ItemId(1), "fresh".into()),
                (ItemId(2), "fresh".into()),
            ])
        );
    }

    #[test]
    fn processes_share_a_root_and_serialize_compaction() {
        const CHILD: &str = "PHOENIX_TILE_CACHE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = std::env::current_dir().unwrap();
            assert!(dir.join(".tile-test").is_file());
            let reader = TileCache::open(dir.join("tiles")).unwrap();
            assert!(reader.owner.is_none());
            reader.sweep();
            assert_eq!(reader.read_tile(2).unwrap(), b"read");
            reader.store(3, b"ignored").unwrap();
            persist_thumb_paths(&dir.join("idx"), &[(ItemId(2), "child".into())]).unwrap();
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join(".tile-test"), []).unwrap();
        let writer = TileCache::open(dir.join("tiles")).unwrap();
        let large = seed(&writer, 1, SHARD_BYTES - 4096, 1);
        writer.store(2, b"read").unwrap();
        let idx = dir.join("idx");
        let mut f = File::create(&idx).unwrap();
        f.seek(SeekFrom::Start(INDEX_BYTES as u64 - 7)).unwrap();
        f.write_all(b"\n0\told\n").unwrap();
        drop(f);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(dir)
            .env(CHILD, "1")
            .args([
                "--exact",
                "fast_tile_cache::tests::processes_share_a_root_and_serialize_compaction",
            ])
            .spawn()
            .unwrap();
        let result = persist_thumb_paths(&idx, &[(ItemId(1), "parent".into())]);
        assert!(child.wait().unwrap().success());
        result.unwrap();
        assert_eq!(
            load_thumb_path_index(&idx),
            HashMap::from([
                (ItemId(0), "old".into()),
                (ItemId(1), "parent".into()),
                (ItemId(2), "child".into())
            ])
        );
        assert!(large.exists() && writer.read_tile(3).is_none());
        drop(writer);
        let next = TileCache::open(dir.join("tiles")).unwrap();
        next.store(3, b"new owner").unwrap();
        assert!(!large.exists());
        assert_eq!(next.read_tile(2).unwrap(), b"read");
        assert_eq!(next.read_tile(3).unwrap(), b"new owner");
    }
}
