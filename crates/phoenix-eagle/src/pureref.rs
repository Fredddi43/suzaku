//! Clean-room PureRef `.pur` scene parser and image extractor (real PureRef 1.x and 2.x formats).
//!
//! Supports both real-world PureRef binary formats:
//!
//! - **PureRef 2.x (2.0 / 2.1+)**: An SQLite 3 database wrapped with a Qt `QDataStream` PureRef
//!   header (`QString` version `"2.x"`, `u32` flags, `qint64` database length at offset 14 for
//!   3-char versions, app version, MD5 checksum `QString`, and JPEG preview thumbnail). The first
//!   `H = file_size - db_len` bytes of the SQLite database (starting with `"SQLite format 3\0"`)
//!   are relocated to the end of the file (`file = header + db[H..] + db[..H]`). Raw un-relocated
//!   SQLite 3 `.pur` files containing PureRef 2.x tables are also accepted. The reassembled
//!   database is opened strictly read-only (`SQLITE_OPEN_READ_ONLY`, `PRAGMA query_only = ON`,
//!   `PRAGMA trusted_schema = OFF`) inside a private `TempDir` and queried defensively via
//!   `sqlite_master` / `PRAGMA table_info` across `items`, `items_images`, `images`,
//!   `items_notes`, `items_drawings`, `items_groups`, and optional canvas/settings tables.
//! - **PureRef 1.x (1.10 / 1.11.x)**: Big-endian Qt `QDataStream` binary file with a 224-byte
//!   header (`QString` `"1.10"` / `"1.11.1"`, item/image counts, `file_length`, canvas rect,
//!   zoom, viewport), followed by an embedded PNG/JPEG image block (with 4-byte duplicate item-ID
//!   and `0xFFFF_FFFF` linked-only markers), `GraphicsImageItem` and `GraphicsTextItem` records
//!   framed by `u64 end_address`, and the trailing `folderLocation` + 20-byte
//!   `(item_id, start_addr, end_addr)` reference table.
//!
//! Security invariants:
//! - Zero `unsafe` code (`#[forbid(unsafe_code)]`).
//! - All file sizes, byte-array lengths, record counts, and `qCompress` uncompressed sizes are
//!   validated against [`PurerefLimits`] *before* allocating. Zlib streams are decoded through
//!   bounded `Read::take` with expansion-ratio checks computed against actual compressed bytes
//!   consumed (`decoder.total_in()`), defeating trailing-zero-padded zip bombs.
//! - Embedded images and temporary SQLite reconstructions live inside a private `0o700` `TempDir`
//!   owned by [`ExtractedPurerefScene`]; dropping it cleans up everything automatically.
//! - Linked local image paths are restricted to the `.pur` file's parent directory subtree, walk
//!   and verify every ancestor component for symlinks / reparse points, reject `..` traversal,
//!   NUL/control characters, and non-regular files, and require both a supported image extension
//!   and matching magic bytes.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::ZlibDecoder;
use phoenix_core::board::{
    DEFAULT_NOTE_HEIGHT, DEFAULT_NOTE_WIDTH, MAX_BOARD_NOTE_CHARS, MAX_COORD_ABS, MAX_ITEM_EXTENT,
    MAX_ITEMS_PER_BOARD, MAX_VIEWPORT_ZOOM, MIN_ITEM_EXTENT, MIN_VIEWPORT_ZOOM, is_valid_hex_color,
    sanitize_board_note,
};
use phoenix_core::{PhoenixError, Result, sanitize_filename};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};

/// Standard SQLite 3 database header magic bytes.
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Minimum opacity kept on imported canvas items so cards remain visible and interactive.
pub const MIN_PUREREF_OPACITY: f32 = 0.05;

/// Small-payload floor (64 KiB) below which decompression-ratio checks do not trigger on tiny
/// compressible headers.
const RATIO_CHECK_FLOOR_BYTES: u64 = 64 * 1024;
/// Maximum initial Vec pre-allocation when decoding untrusted lengths.
const MAX_PREALLOC_BYTES: usize = 64 * 1024;
/// Maximum UTF-16 byte length for any single `QString` field.
const MAX_QSTRING_BYTES: u64 = 1024 * 1024;
/// Fixed header size of PureRef 1.10 / 1.11.x scenes.
const V1_HEADER_BYTES: usize = 224;
/// Maximum recursion depth for nested text children in PureRef 1.x or parent groups in 2.x.
const MAX_HIERARCHY_DEPTH: usize = 64;

/// Allowed lowercase file extensions for linked local image files.
const ALLOWED_LINKED_IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff", "avif", "heic",
];

/// Strict security and resource limits enforced while parsing a `.pur` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PurerefLimits {
    /// Maximum `.pur` file size on disk.
    pub max_file_bytes: u64,
    /// Maximum uncompressed bytes for any single `qCompress` / zlib stream.
    pub max_uncompressed_bytes: u64,
    /// Maximum bytes allowed for any single embedded or linked image.
    pub max_single_image_bytes: u64,
    /// Maximum total bytes written across all extracted embedded images.
    pub max_total_extracted_bytes: u64,
    /// Maximum number of placed items (images + notes) kept for the board.
    pub max_items: usize,
    /// Hard upper bound on raw records / rows declared by a file before rejecting as corrupt.
    pub max_raw_records: usize,
    /// Maximum Unicode scalar values kept per note.
    pub max_note_chars: usize,
    /// Maximum allowed decompression expansion ratio (output / actual consumed compressed bytes)
    /// above 64 KiB.
    pub max_decompression_ratio: u64,
}

impl Default for PurerefLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 512 * 1024 * 1024,             // 512 MiB
            max_uncompressed_bytes: 512 * 1024 * 1024,     // 512 MiB
            max_single_image_bytes: 128 * 1024 * 1024,     // 128 MiB
            max_total_extracted_bytes: 1024 * 1024 * 1024, // 1 GiB
            max_items: MAX_ITEMS_PER_BOARD,
            max_raw_records: 10_000,
            max_note_chars: MAX_BOARD_NOTE_CHARS,
            max_decompression_ratio: 100,
        }
    }
}

/// Detected PureRef scene format version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurerefVersion {
    V1 { minor: u16, patch: u16 },
    V2 { minor: u16, patch: u16 },
}

impl std::fmt::Display for PurerefVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::V1 { minor, patch } => write!(f, "1.{minor}.{patch}"),
            Self::V2 { minor, patch } => write!(f, "2.{minor}.{patch}"),
        }
    }
}

/// Where an imported PureRef image's bytes live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurerefImageSource {
    /// Embedded image extracted into the private `TempDir` owned by [`ExtractedPurerefScene`].
    Embedded(PathBuf),
    /// Existing local regular file referenced by path (validated inside the `.pur` root subtree).
    Linked(PathBuf),
}

impl PurerefImageSource {
    pub fn path(&self) -> &Path {
        match self {
            Self::Embedded(p) | Self::Linked(p) => p.as_path(),
        }
    }
}

/// One parsed image item from a PureRef `.pur` scene.
#[derive(Debug, Clone, PartialEq)]
pub struct PurerefImageItem {
    pub name: String,
    pub source: PurerefImageSource,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub z_index: i32,
    pub flip_h: bool,
    pub grayscale: bool,
    pub rotation_deg: f32,
    pub opacity: f32,
    pub has_non_rectangular_crop: bool,
}

/// One parsed standalone text note from a PureRef `.pur` scene.
#[derive(Debug, Clone, PartialEq)]
pub struct PurerefNoteItem {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub z_index: i32,
    pub rotation_deg: f32,
    pub opacity: f32,
}

/// Structured counts of elements skipped or degraded during `.pur` parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurerefSkipped {
    /// Linked local image files that do not exist on disk.
    pub missing_linked: usize,
    /// Linked local image paths rejected for safety (out-of-root, traversal, NUL, symlink,
    /// non-regular file, or non-image extension).
    pub unsafe_linked: usize,
    /// PureRef 2.x freehand drawings / strokes skipped cleanly.
    pub unsupported_drawings: usize,
    /// Image items carrying non-rectangular crop masks (imported uncropped with warning).
    pub non_rectangular_crops: usize,
    /// Unknown item types skipped cleanly.
    pub unknown_elements: usize,
    /// Items beyond `limits.max_items` (`MAX_ITEMS_PER_BOARD`) omitted to fit board bounds.
    pub truncated_over_limit: usize,
    /// Embedded images that were empty, malformed, or unsupported.
    pub invalid_images: usize,
}

impl PurerefSkipped {
    pub fn total_skipped(&self) -> usize {
        self.missing_linked
            + self.unsafe_linked
            + self.unsupported_drawings
            + self.unknown_elements
            + self.truncated_over_limit
            + self.invalid_images
    }
}

/// Safely extracted `.pur` scene inside a private temporary directory.
/// Dropping this value removes the temporary directory automatically.
#[derive(Debug)]
pub struct ExtractedPurerefScene {
    _temp_dir: tempfile::TempDir,
    pub version: PurerefVersion,
    pub background_hex: Option<String>,
    pub viewport: Option<(f32, f32, f32)>,
    pub images: Vec<PurerefImageItem>,
    pub notes: Vec<PurerefNoteItem>,
    pub skipped: PurerefSkipped,
    pub warnings: Vec<String>,
}

/// Returns `true` when `path` has a `.pur` extension (case-insensitive).
pub fn is_pureref_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pur"))
}

/// Parses and extracts a PureRef `.pur` scene file using default [`PurerefLimits`].
pub fn extract_pureref(path: &Path) -> Result<ExtractedPurerefScene> {
    extract_pureref_with_limits(path, PurerefLimits::default())
}

/// Parses and extracts a PureRef `.pur` scene file enforcing strict security `limits`.
///
/// Linked local image paths are only resolved when they lie safely inside `path`'s parent
/// directory subtree with no symlinked components.
pub fn extract_pureref_with_limits(
    path: &Path,
    limits: PurerefLimits,
) -> Result<ExtractedPurerefScene> {
    phoenix_db::layout::require_plain(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(PhoenixError::InvalidInput(
            "PureRef scene path is not a regular file".into(),
        ));
    }
    if meta.len() == 0 {
        return Err(PhoenixError::InvalidInput(
            "PureRef scene file is empty".into(),
        ));
    }
    if meta.len() > limits.max_file_bytes {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef scene exceeds maximum file size ({} bytes)",
            limits.max_file_bytes
        )));
    }

    let allowed_root = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(|p| std::fs::canonicalize(p).ok());

    let file = File::open(path)?;
    let raw = read_bounded(file, limits.max_file_bytes)?;
    parse_pureref_bytes_in(&raw, limits, allowed_root.as_deref(), None)
}

/// Parses a PureRef `.pur` byte buffer into a validated [`ExtractedPurerefScene`].
///
/// Because no `.pur` file path is supplied, linked local image paths are rejected as
/// `unsafe_linked` unless a caller uses [`extract_pureref_with_limits`] or
/// [`parse_pureref_bytes_with_root`].
pub fn parse_pureref_bytes(raw: &[u8], limits: PurerefLimits) -> Result<ExtractedPurerefScene> {
    parse_pureref_bytes_in(raw, limits, None, None)
}

/// Parses a PureRef `.pur` byte buffer while allowing linked local image paths strictly within
/// `allowed_root`.
pub fn parse_pureref_bytes_with_root(
    raw: &[u8],
    limits: PurerefLimits,
    allowed_root: Option<&Path>,
) -> Result<ExtractedPurerefScene> {
    let canon_root = allowed_root.and_then(|p| std::fs::canonicalize(p).ok());
    parse_pureref_bytes_in(raw, limits, canon_root.as_deref(), None)
}

fn parse_pureref_bytes_in(
    raw: &[u8],
    limits: PurerefLimits,
    allowed_root: Option<&Path>,
    temp_parent: Option<&Path>,
) -> Result<ExtractedPurerefScene> {
    if raw.len() as u64 > limits.max_file_bytes {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef scene exceeds maximum file size ({} bytes)",
            limits.max_file_bytes
        )));
    }
    if raw.len() < 16 {
        return Err(PhoenixError::InvalidInput(
            "truncated PureRef .pur file header".into(),
        ));
    }

    let temp_dir = create_private_tempdir_in(temp_parent)?;
    let mut ctx = ExtractCtx {
        root: temp_dir.path().to_path_buf(),
        allowed_root: allowed_root.map(Path::to_path_buf),
        limits,
        total_extracted_bytes: 0,
        next_image_seq: 1,
        images: Vec::new(),
        notes: Vec::new(),
        skipped: PurerefSkipped::default(),
        warnings: Vec::new(),
        background_hex: None,
        viewport: None,
    };

    // 1. Raw un-relocated SQLite 3 database (must contain PureRef 2.x tables).
    let version = if raw.len() >= 100 && &raw[..16] == SQLITE_MAGIC {
        let db_path = temp_dir.path().join("scene.sqlite");
        write_bytes_file(&db_path, raw)?;
        let ver = parse_v2_sqlite(
            &db_path,
            PurerefVersion::V2 { minor: 0, patch: 0 },
            &mut ctx,
        )?;
        let _ = std::fs::remove_file(&db_path);
        ver
    } else if let Some(v2_hdr) = detect_v2_relocated_header(raw) {
        // 2. Real PureRef 2.x (2.0 / 2.1+) relocated-header SQLite 3 container:
        //    file = header[0..H] + db[H..db_len] + db[0..H]
        let db_path = temp_dir.path().join("scene.sqlite");
        reassemble_v2_sqlite(raw, &v2_hdr, &db_path)?;
        let ver = parse_v2_sqlite(&db_path, v2_hdr.version, &mut ctx)?;
        let _ = std::fs::remove_file(&db_path);
        ver
    } else if let Some((ver, vlen)) = detect_v1_header(raw) {
        // 3. Real PureRef 1.x (1.10 / 1.11.x) binary scene format.
        parse_v1_real(raw, vlen, &mut ctx)?;
        ver
    } else {
        return Err(PhoenixError::InvalidInput(
            "invalid PureRef .pur file: unrecognized PureRef 1.x or 2.x header".into(),
        ));
    };

    Ok(ExtractedPurerefScene {
        _temp_dir: temp_dir,
        version,
        background_hex: ctx.background_hex,
        viewport: ctx.viewport,
        images: ctx.images,
        notes: ctx.notes,
        skipped: ctx.skipped,
        warnings: ctx.warnings,
    })
}

// ── Real PureRef 2.x Detection & Relocated-Header SQLite Reassembly ──────────────────────────

struct V2HeaderInfo {
    version: PurerefVersion,
    header_len: usize,
    db_len: usize,
}

/// Detects a real PureRef 2.x header:
/// `QString "2.x"` | `u32` | `qint64 db_len` | `QString app_ver` | `QString md5_hash` | `u32 thumb_len + thumb`
/// with `db[0..H]` relocated to `raw[db_len..]` starting with `"SQLite format 3\0"`.
fn detect_v2_relocated_header(raw: &[u8]) -> Option<V2HeaderInfo> {
    if raw.len() < 122 {
        return None;
    }
    let vlen = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    if !(4..=32).contains(&vlen) || !vlen.is_multiple_of(2) {
        return None;
    }
    // Offset of qint64 db_len: 4 (vlen) + vlen (UTF-16BE version) + 4 (uint32 field).
    // For "2.1" (vlen = 6), this is exact offset 14..22!
    let dblen_off = 4 + vlen + 4;
    if raw.len() < dblen_off + 8 {
        return None;
    }
    let ver_str = decode_utf16be(&raw[4..4 + vlen]);
    let (major, minor, patch) = parse_version_triple(&ver_str)?;
    if major != 2 {
        return None;
    }
    let db_len_i64 = i64::from_be_bytes([
        raw[dblen_off],
        raw[dblen_off + 1],
        raw[dblen_off + 2],
        raw[dblen_off + 3],
        raw[dblen_off + 4],
        raw[dblen_off + 5],
        raw[dblen_off + 6],
        raw[dblen_off + 7],
    ]);
    if db_len_i64 < 100 {
        return None;
    }
    let db_len = usize::try_from(db_len_i64).ok()?;
    if db_len >= raw.len() {
        return None;
    }
    let header_len = raw.len().checked_sub(db_len)?;
    // Must cover at least the version + flags + db_len and leave >= 16 bytes for SQLite magic.
    if header_len < dblen_off + 8 || header_len >= db_len {
        return None;
    }
    if db_len.checked_add(16)? > raw.len() {
        return None;
    }
    if &raw[db_len..db_len + 16] != SQLITE_MAGIC {
        return None;
    }
    Some(V2HeaderInfo {
        version: PurerefVersion::V2 { minor, patch },
        header_len,
        db_len,
    })
}

fn reassemble_v2_sqlite(raw: &[u8], hdr: &V2HeaderInfo, dest: &Path) -> Result<()> {
    let mut out = File::create(dest)?;
    // Relocated SQLite header bytes `db[0..H]` live at `raw[db_len..]`.
    out.write_all(&raw[hdr.db_len..])?;
    // Remaining SQLite bytes `db[H..db_len]` live at `raw[H..db_len]`.
    out.write_all(&raw[hdr.header_len..hdr.db_len])?;
    out.flush()?;
    Ok(())
}

fn write_bytes_file(dest: &Path, bytes: &[u8]) -> Result<()> {
    let mut out = File::create(dest)?;
    out.write_all(bytes)?;
    out.flush()?;
    Ok(())
}

// ── Real PureRef 2.x SQLite Schema Reader ────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct Affine2D {
    m11: f64,
    m12: f64,
    m21: f64,
    m22: f64,
    dx: f64,
    dy: f64,
}

impl Default for Affine2D {
    fn default() -> Self {
        Self {
            m11: 1.0,
            m12: 0.0,
            m21: 0.0,
            m22: 1.0,
            dx: 0.0,
            dy: 0.0,
        }
    }
}

impl Affine2D {
    /// Applies `self`, then `parent` (Qt row-vector convention).
    fn compose(self, parent: Self) -> Self {
        Self {
            m11: self.m11 * parent.m11 + self.m12 * parent.m21,
            m12: self.m11 * parent.m12 + self.m12 * parent.m22,
            m21: self.m21 * parent.m11 + self.m22 * parent.m21,
            m22: self.m21 * parent.m12 + self.m22 * parent.m22,
            dx: self.dx * parent.m11 + self.dy * parent.m21 + parent.dx,
            dy: self.dx * parent.m12 + self.dy * parent.m22 + parent.dy,
        }
    }
}

fn parse_v2_sqlite(
    db_path: &Path,
    default_version: PurerefVersion,
    ctx: &mut ExtractCtx,
) -> Result<PurerefVersion> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| PhoenixError::InvalidInput(format!("invalid PureRef 2.x SQLite database: {e}")))?;
    // Defense in depth against untrusted SQLite files.
    let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;");

    let tables = list_sqlite_tables(&conn)?;
    if !tables.contains("items") {
        return Err(PhoenixError::InvalidInput(
            "SQLite database is missing PureRef 2.x `items` table".into(),
        ));
    }

    // 1. Optional scene / canvas settings (background color, viewport).
    read_v2_scene_settings(&conn, &tables, ctx);

    // 2. Count unsupported PureRef 2.x drawings cleanly.
    if tables.contains("items_drawings") {
        let drawing_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM items_drawings", [], |r| r.get(0))
            .unwrap_or(0);
        if drawing_count > 0 {
            let n = usize::try_from(drawing_count).unwrap_or(usize::MAX);
            ctx.skipped.unsupported_drawings = ctx.skipped.unsupported_drawings.saturating_add(n);
            ctx.push_warning(format!(
                "Skipped {n} unsupported PureRef 2.x freehand drawing(s)"
            ));
        }
    }

    // 3. Read `items` rows (enforce hard cap BEFORE loading rows).
    let item_row_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .map_err(|e| PhoenixError::InvalidInput(format!("cannot query PureRef items: {e}")))?;
    if item_row_count < 0 || (item_row_count as usize) > ctx.limits.max_raw_records {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef 2.x scene declares {item_row_count} items, exceeding safety limit of {}",
            ctx.limits.max_raw_records
        )));
    }

    let item_cols = table_columns(&conn, "items")?;
    struct RawItemRow {
        parent: i64,
        name: String,
        local: Affine2D,
        z: f64,
        opacity: f64,
    }

    let sel_parent = if item_cols.contains("parent") {
        "parent"
    } else {
        "-1"
    };
    let sel_name = if item_cols.contains("name") {
        "name"
    } else {
        "NULL"
    };
    let sel_transform = if item_cols.contains("transform") {
        "transform"
    } else {
        "NULL"
    };
    let sel_sort = if item_cols.contains("sort_order") {
        "sort_order"
    } else {
        "0"
    };
    let sel_z = if item_cols.contains("z") { "z" } else { "0.0" };
    let sel_opacity = if item_cols.contains("opacity") {
        "opacity"
    } else {
        "1.0"
    };

    let sql = format!(
        "SELECT id, {sel_parent}, {sel_name}, {sel_transform}, {sel_sort}, {sel_z}, {sel_opacity} FROM items"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| PhoenixError::InvalidInput(format!("cannot read PureRef items table: {e}")))?;
    let mut items_by_id: HashMap<i64, RawItemRow> = HashMap::new();
    let mut ordered_ids: Vec<(i64, i64, i64)> = Vec::new(); // (z_key, sort_order, id)

    let mut rows = stmt
        .query([])
        .map_err(|e| PhoenixError::InvalidInput(format!("query PureRef items: {e}")))?;
    while let Some(row) = rows
        .next()
        .map_err(|e| PhoenixError::InvalidInput(format!("read PureRef item row: {e}")))?
    {
        let id: i64 = row.get(0).unwrap_or(0);
        let parent: i64 = row.get(1).unwrap_or(-1);
        let name = sql_value_to_string(row.get_ref(2).ok()).unwrap_or_default();
        let local = row
            .get_ref(3)
            .ok()
            .and_then(sql_value_to_qtransform)
            .unwrap_or_default();
        let sort_order: i64 = row.get(4).unwrap_or(0);
        let z: f64 = row.get(5).unwrap_or(0.0);
        let opacity: f64 = row.get(6).unwrap_or(1.0);
        let z_sort = if z.is_finite() {
            (z * 1000.0).clamp(-1e12, 1e12) as i64
        } else {
            0
        };
        ordered_ids.push((z_sort, sort_order, id));
        items_by_id.insert(
            id,
            RawItemRow {
                parent,
                name,
                local,
                z,
                opacity,
            },
        );
    }
    drop(rows);
    drop(stmt);

    // Resolve world transforms composing through `items_groups` / parent chains (cycle-safe).
    let mut world_cache: HashMap<i64, Affine2D> = HashMap::with_capacity(items_by_id.len());
    for &id in items_by_id.keys() {
        let mut chain = Vec::new();
        let mut cur = id;
        let mut seen = HashSet::new();
        while let Some(node) = items_by_id.get(&cur) {
            if !seen.insert(cur) || chain.len() >= MAX_HIERARCHY_DEPTH {
                break;
            }
            chain.push(node.local);
            if node.parent < 0 || !items_by_id.contains_key(&node.parent) {
                break;
            }
            cur = node.parent;
        }
        let mut acc = Affine2D::default();
        for t in chain {
            acc = acc.compose(t);
        }
        world_cache.insert(id, acc);
    }

    // 4. Identify item kinds from subtype tables.
    let mut group_ids: HashSet<i64> = HashSet::new();
    if tables.contains("items_groups")
        && let Ok(mut s) = conn.prepare("SELECT id FROM items_groups")
        && let Ok(mut r) = s.query([])
    {
        while let Ok(Some(row)) = r.next() {
            if let Ok(id) = row.get::<_, i64>(0) {
                group_ids.insert(id);
            }
        }
    }

    let mut drawing_ids: HashSet<i64> = HashSet::new();
    if tables.contains("items_drawings")
        && let Ok(mut s) = conn.prepare("SELECT id FROM items_drawings")
        && let Ok(mut r) = s.query([])
    {
        while let Ok(Some(row)) = r.next() {
            if let Ok(id) = row.get::<_, i64>(0) {
                drawing_ids.insert(id);
            }
        }
    }

    // 5. Load `items_images` metadata (deferring `images.data` BLOB read until item is kept!).
    struct RawImagePlacement {
        image_id: Option<i64>,
        image_transform: Affine2D,
        grayscale: bool,
        opacity_override: Option<f64>,
        non_rect_crop: bool,
    }
    let mut image_placements: HashMap<i64, RawImagePlacement> = HashMap::new();
    if tables.contains("items_images") {
        let ii_cols = table_columns(&conn, "items_images")?;
        let col_image = first_col(&ii_cols, &["image", "image_id", "asset_id"]);
        let col_itr = first_col(&ii_cols, &["image_transform"]);
        let col_gray = first_col(&ii_cols, &["grayscale", "desaturate", "is_grayscale"]);
        let col_op = first_col(&ii_cols, &["opacity"]);
        let col_crop = first_col(
            &ii_cols,
            &[
                "crop_path",
                "clip_path",
                "crop_points",
                "crop_polygon",
                "crop",
            ],
        );
        let q = format!(
            "SELECT id, {}, {}, {}, {}, {} FROM items_images",
            col_image.unwrap_or("NULL"),
            col_itr.unwrap_or("NULL"),
            col_gray.unwrap_or("0"),
            col_op.unwrap_or("NULL"),
            col_crop.unwrap_or("NULL"),
        );
        if let Ok(mut s) = conn.prepare(&q)
            && let Ok(mut r) = s.query([])
        {
            while let Ok(Some(row)) = r.next() {
                let id: i64 = row.get(0).unwrap_or(0);
                let image_id: Option<i64> = row.get(1).ok();
                let image_transform = row
                    .get_ref(2)
                    .ok()
                    .and_then(sql_value_to_qtransform)
                    .unwrap_or_default();
                let grayscale: bool = row.get::<_, i64>(3).unwrap_or(0) != 0;
                let opacity_override: Option<f64> = row.get(4).ok();
                let non_rect_crop = row
                    .get_ref(5)
                    .ok()
                    .is_some_and(sql_value_indicates_non_rect_crop);
                image_placements.insert(
                    id,
                    RawImagePlacement {
                        image_id,
                        image_transform,
                        grayscale,
                        opacity_override,
                        non_rect_crop,
                    },
                );
            }
        }
    }

    // 6. Load `items_notes`.
    struct RawNoteRow {
        text: String,
        width: f64,
        height: f64,
        opacity_override: Option<f64>,
    }
    let mut notes_by_id: HashMap<i64, RawNoteRow> = HashMap::new();
    if tables.contains("items_notes") {
        let in_cols = table_columns(&conn, "items_notes")?;
        let col_text = first_col(&in_cols, &["text", "content", "html", "body", "note"]);
        let col_w = first_col(&in_cols, &["width"]);
        let col_h = first_col(&in_cols, &["height"]);
        let col_op = first_col(&in_cols, &["opacity"]);
        let q = format!(
            "SELECT id, {}, {}, {}, {} FROM items_notes",
            col_text.unwrap_or("''"),
            col_w.unwrap_or("0.0"),
            col_h.unwrap_or("0.0"),
            col_op.unwrap_or("NULL"),
        );
        if let Ok(mut s) = conn.prepare(&q)
            && let Ok(mut r) = s.query([])
        {
            while let Ok(Some(row)) = r.next() {
                let id: i64 = row.get(0).unwrap_or(0);
                let text = sql_value_to_string(row.get_ref(1).ok()).unwrap_or_default();
                let width: f64 = row.get(2).unwrap_or(0.0);
                let height: f64 = row.get(3).unwrap_or(0.0);
                let opacity_override: Option<f64> = row.get(4).ok();
                notes_by_id.insert(
                    id,
                    RawNoteRow {
                        text,
                        width,
                        height,
                        opacity_override,
                    },
                );
            }
        }
    }

    // Prepare lazy lookup for `images` rows so truncated items never copy image BLOBs.
    let img_cols = if tables.contains("images") {
        table_columns(&conn, "images")?
    } else {
        HashSet::new()
    };
    let img_data_col = first_col(
        &img_cols,
        &["data", "image_data", "binary", "bytes", "blob"],
    );
    let img_w_col = first_col(&img_cols, &["width"]);
    let img_h_col = first_col(&img_cols, &["height"]);
    let img_src_col = first_col(&img_cols, &["source", "file_path", "path"]);
    let img_org_col = first_col(&img_cols, &["origin", "name", "filename"]);
    let img_query = tables.contains("images").then(|| {
        format!(
            "SELECT {}, {}, {}, {}, {} FROM images WHERE id = ?1",
            img_data_col.unwrap_or("NULL"),
            img_w_col.unwrap_or("0"),
            img_h_col.unwrap_or("0"),
            img_src_col.unwrap_or("NULL"),
            img_org_col.unwrap_or("NULL"),
        )
    });
    let mut img_stmt = img_query.as_deref().and_then(|q| conn.prepare(q).ok());

    let mut extracted_assets: HashMap<i64, ExtractedV2Image> = HashMap::new();

    // Sort placements in scene stacking order and extract up to `limits.max_items`.
    ordered_ids.sort_unstable();
    for (_, _, id) in ordered_ids {
        let Some(item) = items_by_id.get(&id) else {
            continue;
        };
        if group_ids.contains(&id) || drawing_ids.contains(&id) {
            continue;
        }
        let world = world_cache.get(&id).copied().unwrap_or_default();

        if let Some(img_pl) = image_placements.get(&id) {
            if ctx.placed_count() >= ctx.limits.max_items {
                ctx.skipped.truncated_over_limit += 1;
                continue;
            }
            let Some(image_id) = img_pl.image_id else {
                ctx.skipped.invalid_images += 1;
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(e) = extracted_assets.entry(image_id)
                && let Some(stmt) = img_stmt.as_mut()
            {
                let asset = load_v2_image_asset(stmt, image_id, &item.name, ctx)?;
                e.insert(asset);
            }
            let Some(asset) = extracted_assets.get(&image_id) else {
                ctx.skipped.invalid_images += 1;
                continue;
            };
            let source = match &asset.source {
                Some(src) => src.clone(),
                None => continue, // already counted as missing/unsafe/invalid
            };

            if img_pl.non_rect_crop {
                ctx.skipped.non_rectangular_crops += 1;
                ctx.push_warning(format!(
                    "Image `{}` has a non-rectangular crop mask; imported uncropped",
                    if item.name.trim().is_empty() {
                        "untitled"
                    } else {
                        item.name.trim()
                    }
                ));
            }

            let full = img_pl.image_transform.compose(world);
            let dec =
                decompose_qtransform(full.m11, full.m12, full.m21, full.m22, full.dx, full.dy);
            let (nat_w, nat_h) = asset
                .dimensions
                .filter(|&(w, h)| w > 0 && h > 0)
                .map_or((320.0, 240.0), |(w, h)| (f64::from(w), f64::from(h)));
            let width = clamp_extent((nat_w * dec.sx) as f32);
            let height = clamp_extent((nat_h * dec.sy) as f32);
            let opacity = clamp_opacity(img_pl.opacity_override.unwrap_or(item.opacity));
            let name = if !item.name.trim().is_empty() {
                item.name.trim().to_string()
            } else if !asset.label.trim().is_empty() {
                asset.label.trim().to_string()
            } else {
                format!("pureref_image_{:04}", ctx.images.len() + 1)
            };

            ctx.images.push(PurerefImageItem {
                name,
                source,
                x: clamp_coord(dec.tx as f32),
                y: clamp_coord(dec.ty as f32),
                width,
                height,
                z_index: normalize_z(item.z, ctx.placed_count()),
                flip_h: dec.flip_h,
                grayscale: img_pl.grayscale,
                rotation_deg: normalize_rotation(dec.rotation_deg),
                opacity,
                has_non_rectangular_crop: img_pl.non_rect_crop,
            });
        } else if let Some(note_row) = notes_by_id.get(&id) {
            if ctx.placed_count() >= ctx.limits.max_items {
                ctx.skipped.truncated_over_limit += 1;
                continue;
            }
            let dec = decompose_qtransform(
                world.m11, world.m12, world.m21, world.m22, world.dx, world.dy,
            );
            let w = if note_row.width.is_finite() && note_row.width > 0.0 {
                note_row.width * dec.sx
            } else {
                f64::from(DEFAULT_NOTE_WIDTH) * dec.sx
            };
            let h = if note_row.height.is_finite() && note_row.height > 0.0 {
                note_row.height * dec.sy
            } else {
                f64::from(DEFAULT_NOTE_HEIGHT) * dec.sy
            };
            ctx.ingest_note_record(
                &note_row.text,
                dec.tx,
                dec.ty,
                w,
                h,
                item.z,
                dec.rotation_deg,
                note_row.opacity_override.unwrap_or(item.opacity),
            );
        } else {
            ctx.skipped.unknown_elements += 1;
            ctx.push_warning(format!("Skipped unknown PureRef 2.x item #{id}"));
        }
    }

    if ctx.skipped.truncated_over_limit > 0 {
        ctx.push_warning(format!(
            "Truncated {} item(s) beyond board limit ({})",
            ctx.skipped.truncated_over_limit, ctx.limits.max_items
        ));
    }

    let _ = (items_by_id.len(),); // keep clear reference
    Ok(default_version)
}

struct ExtractedV2Image {
    source: Option<PurerefImageSource>,
    dimensions: Option<(u32, u32)>,
    label: String,
}

fn load_v2_image_asset(
    stmt: &mut rusqlite::Statement<'_>,
    image_id: i64,
    hint_name: &str,
    ctx: &mut ExtractCtx,
) -> Result<ExtractedV2Image> {
    let mut rows = stmt
        .query([image_id])
        .map_err(|e| PhoenixError::InvalidInput(format!("query PureRef image #{image_id}: {e}")))?;
    let Some(row) = rows
        .next()
        .map_err(|e| PhoenixError::InvalidInput(format!("read PureRef image #{image_id}: {e}")))?
    else {
        ctx.skipped.invalid_images += 1;
        return Ok(ExtractedV2Image {
            source: None,
            dimensions: None,
            label: String::new(),
        });
    };

    let width: i64 = row.get(1).unwrap_or(0);
    let height: i64 = row.get(2).unwrap_or(0);
    let db_dims = if width > 0 && height > 0 {
        Some((width as u32, height as u32))
    } else {
        None
    };
    let source_str = sql_value_to_string(row.get_ref(3).ok()).unwrap_or_default();
    let origin_str = sql_value_to_string(row.get_ref(4).ok()).unwrap_or_default();
    let label = if !hint_name.trim().is_empty() {
        hint_name.trim().to_string()
    } else if !origin_str.trim().is_empty() {
        origin_str.trim().to_string()
    } else {
        source_str.trim().to_string()
    };

    // Borrow BLOB directly when possible, or decode latin-1 TEXT without unnecessary intermediate copies.
    let raw_data_opt: Option<std::borrow::Cow<'_, [u8]>> = match row.get_ref(0) {
        Ok(ValueRef::Blob(b)) if !b.is_empty() => Some(std::borrow::Cow::Borrowed(b)),
        Ok(ValueRef::Text(t)) if !t.is_empty() => {
            let s = std::str::from_utf8(t).unwrap_or("");
            let latin1: Vec<u8> = s.chars().map(|c| c as u8).collect();
            if latin1.is_empty() {
                None
            } else {
                Some(std::borrow::Cow::Owned(latin1))
            }
        }
        _ => None,
    };

    if let Some(bytes) = raw_data_opt {
        if bytes.len() as u64 > ctx.limits.max_single_image_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "embedded image #{image_id} exceeds maximum single-image size ({} bytes)",
                ctx.limits.max_single_image_bytes
            )));
        }
        return match ctx.write_embedded_image(&bytes, &label)? {
            Some(written) => Ok(ExtractedV2Image {
                source: Some(PurerefImageSource::Embedded(written.path)),
                dimensions: db_dims.or(written.natural_size),
                label,
            }),
            None => {
                ctx.skipped.invalid_images += 1;
                ctx.push_warning(format!(
                    "Skipped image #{image_id} with unrecognized embedded format"
                ));
                Ok(ExtractedV2Image {
                    source: None,
                    dimensions: db_dims,
                    label,
                })
            }
        };
    }

    // No embedded payload: attempt safe linked-path resolution (strictly inside `.pur` root).
    let candidate = if !source_str.trim().is_empty() {
        source_str.trim()
    } else {
        origin_str.trim()
    };
    if !candidate.is_empty() {
        match validate_linked_image_path(
            candidate,
            ctx.allowed_root.as_deref(),
            ctx.limits.max_single_image_bytes,
        ) {
            LinkedPathCheck::Valid(canon) => {
                let dims = db_dims.or_else(|| {
                    image::ImageReader::open(&canon)
                        .ok()
                        .and_then(|r| r.with_guessed_format().ok())
                        .and_then(|r| r.into_dimensions().ok())
                });
                return Ok(ExtractedV2Image {
                    source: Some(PurerefImageSource::Linked(canon)),
                    dimensions: dims,
                    label,
                });
            }
            LinkedPathCheck::Missing(missing) => {
                ctx.skipped.missing_linked += 1;
                ctx.push_warning(format!("Skipped missing linked image: {missing}"));
                return Ok(ExtractedV2Image {
                    source: None,
                    dimensions: db_dims,
                    label,
                });
            }
            LinkedPathCheck::Unsafe(reason) => {
                ctx.skipped.unsafe_linked += 1;
                ctx.push_warning(format!("Skipped unsafe linked image path: {reason}"));
                return Ok(ExtractedV2Image {
                    source: None,
                    dimensions: db_dims,
                    label,
                });
            }
        }
    }

    ctx.skipped.invalid_images += 1;
    ctx.push_warning(format!(
        "Skipped image #{image_id} with neither embedded data nor linked path"
    ));
    Ok(ExtractedV2Image {
        source: None,
        dimensions: db_dims,
        label,
    })
}

fn list_sqlite_tables(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .map_err(|e| PhoenixError::InvalidInput(format!("read sqlite_master: {e}")))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| PhoenixError::InvalidInput(format!("query sqlite_master: {e}")))?;
    let mut tables = HashSet::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| PhoenixError::InvalidInput(format!("iter sqlite_master: {e}")))?
    {
        if let Ok(name) = row.get::<_, String>(0) {
            tables.insert(name);
        }
    }
    Ok(tables)
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    // Only called with static allowlisted table names.
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| PhoenixError::InvalidInput(format!("PRAGMA table_info({table}): {e}")))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| PhoenixError::InvalidInput(format!("query table_info({table}): {e}")))?;
    let mut cols = HashSet::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| PhoenixError::InvalidInput(format!("iter table_info({table}): {e}")))?
    {
        if let Ok(name) = row.get::<_, String>(1) {
            cols.insert(name);
        }
    }
    Ok(cols)
}

fn first_col<'a>(cols: &HashSet<String>, candidates: &[&'a str]) -> Option<&'a str> {
    candidates.iter().copied().find(|&c| cols.contains(c))
}

fn read_v2_scene_settings(conn: &Connection, tables: &HashSet<String>, ctx: &mut ExtractCtx) {
    for table in ["scene", "settings", "canvas", "meta", "properties", "board"] {
        if !tables.contains(table) {
            continue;
        }
        let Ok(cols) = table_columns(conn, table) else {
            continue;
        };
        if let Some(bg_col) = first_col(
            &cols,
            &["background_color", "background", "bg_color", "canvas_color"],
        ) {
            let q = format!("SELECT {bg_col} FROM {table} LIMIT 1");
            if let Ok(mut stmt) = conn.prepare(&q)
                && let Ok(mut rows) = stmt.query([])
                && let Ok(Some(row)) = rows.next()
                && let Ok(val) = row.get_ref(0)
                && let Some(hex) = sql_value_to_hex_color(val)
            {
                ctx.background_hex = Some(hex);
                return;
            }
        }
        if let (Some(k_col), Some(v_col)) = (
            first_col(&cols, &["key", "name", "setting"]),
            first_col(&cols, &["value", "val"]),
        ) {
            let q = format!("SELECT {k_col}, {v_col} FROM {table}");
            if let Ok(mut stmt) = conn.prepare(&q)
                && let Ok(mut rows) = stmt.query([])
            {
                while let Ok(Some(row)) = rows.next() {
                    let key = sql_value_to_string(row.get_ref(0).ok())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    if key.contains("background")
                        && let Ok(val) = row.get_ref(1)
                        && let Some(hex) = sql_value_to_hex_color(val)
                    {
                        ctx.background_hex = Some(hex);
                        return;
                    }
                }
            }
        }
    }
}

fn sql_value_to_string(val: Option<ValueRef<'_>>) -> Option<String> {
    match val? {
        ValueRef::Text(b) => Some(String::from_utf8_lossy(b).into_owned()),
        ValueRef::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    }
}

fn sql_value_to_raw_qt_bytes(val: ValueRef<'_>) -> Option<Vec<u8>> {
    match val {
        ValueRef::Blob(b) => Some(b.to_vec()),
        ValueRef::Text(b) => {
            // PureRef 2.x stores Qt QVariant binary bytes as TEXT of latin-1 code points.
            let s = std::str::from_utf8(b).ok()?;
            Some(s.chars().map(|c| c as u8).collect())
        }
        _ => None,
    }
}

/// Decodes a PureRef 2.x SQLite `QVariant(QTransform)` (5-byte header + 9 BE `f64`s = 77 bytes)
/// or raw 72-byte `QTransform`.
fn sql_value_to_qtransform(val: ValueRef<'_>) -> Option<Affine2D> {
    let raw = sql_value_to_raw_qt_bytes(val)?;
    let slice = if raw.len() >= 77 {
        // 4-byte QMetaType id + 1-byte is_null flag + 72-byte QTransform
        if raw[4] != 0 {
            return None;
        }
        &raw[5..77]
    } else if raw.len() == 72 {
        &raw[..72]
    } else {
        return None;
    };
    let mut m = [0.0f64; 9];
    for (dst, chunk) in m.iter_mut().zip(slice.as_chunks::<8>().0) {
        *dst = f64::from_be_bytes(*chunk);
    }
    Some(Affine2D {
        m11: m[0],
        m12: m[1],
        m21: m[3],
        m22: m[4],
        dx: m[6],
        dy: m[7],
    })
}

fn sql_value_to_hex_color(val: ValueRef<'_>) -> Option<String> {
    match val {
        ValueRef::Text(b) => {
            let s = std::str::from_utf8(b).ok()?;
            let trimmed = s.trim();
            if is_valid_hex_color(trimmed) {
                return Some(trimmed.to_ascii_uppercase());
            }
            // Try Qt QVariant(QColor) encoded as latin-1 TEXT.
            let raw: Vec<u8> = s.chars().map(|c| c as u8).collect();
            decode_qt_color_bytes(&raw)
        }
        ValueRef::Blob(b) => decode_qt_color_bytes(b),
        ValueRef::Integer(argb) => {
            let u = argb as u32;
            let r = ((u >> 16) & 0xFF) as u8;
            let g = ((u >> 8) & 0xFF) as u8;
            let b = (u & 0xFF) as u8;
            Some(format!("#{r:02X}{g:02X}{b:02X}"))
        }
        _ => None,
    }
}

fn decode_qt_color_bytes(raw: &[u8]) -> Option<String> {
    // QVariant(QColor): 4-byte type + 1-byte null flag + 11-byte QColor (16 bytes)
    let slice = if raw.len() >= 16 && raw[4] == 0 {
        &raw[5..16]
    } else if raw.len() == 11 {
        raw
    } else {
        return None;
    };
    let spec = slice[0] as i8;
    if spec != 1 && spec != 5 {
        return None;
    }
    let r = (u16::from_be_bytes([slice[3], slice[4]]) >> 8) as u8;
    let g = (u16::from_be_bytes([slice[5], slice[6]]) >> 8) as u8;
    let b = (u16::from_be_bytes([slice[7], slice[8]]) >> 8) as u8;
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}

fn sql_value_indicates_non_rect_crop(val: ValueRef<'_>) -> bool {
    match val {
        ValueRef::Null => false,
        ValueRef::Integer(n) => n > 1,
        ValueRef::Text(b) => {
            let s = String::from_utf8_lossy(b);
            let t = s.trim();
            !t.is_empty()
                && t != "0"
                && !t.eq_ignore_ascii_case("rect")
                && !t.eq_ignore_ascii_case("none")
        }
        ValueRef::Blob(b) => !b.is_empty(),
        ValueRef::Real(_) => false,
    }
}

// ── Real PureRef 1.x (1.10 / 1.11.x) Binary Parser ───────────────────────────────────────────

/// Detects a real PureRef 1.x 224-byte header starting with a UTF-16BE `QString` `"1.x"`.
fn detect_v1_header(raw: &[u8]) -> Option<(PurerefVersion, usize)> {
    if raw.len() < V1_HEADER_BYTES {
        return None;
    }
    let vlen = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    if !(4..=32).contains(&vlen) || !vlen.is_multiple_of(2) || 4 + vlen + 16 > V1_HEADER_BYTES {
        return None;
    }
    let ver_str = decode_utf16be(&raw[4..4 + vlen]);
    let (major, minor, patch) = parse_version_triple(&ver_str)?;
    if major != 1 {
        return None;
    }
    Some((PurerefVersion::V1 { minor, patch }, vlen))
}

#[derive(Debug, Clone, Copy)]
enum V1ImageSlot {
    Embedded { start: usize, end: usize },
    DuplicateOf { start: usize, orig_item_id: u32 },
    LinkedOnly { start: usize },
}

impl V1ImageSlot {
    fn start(self) -> usize {
        match self {
            Self::Embedded { start, .. }
            | Self::DuplicateOf { start, .. }
            | Self::LinkedOnly { start } => start,
        }
    }
}

struct V1ImageRecord {
    id: u32,
    name: String,
    source: String,
    matrix: Affine2D,
    x: f64,
    y: f64,
    z_layer: f64,
    non_rect_crop: bool,
    order: usize,
}

struct V1NoteRecord {
    text: String,
    matrix: Affine2D,
    x: f64,
    y: f64,
    z_layer: f64,
    opacity: f64,
    order: usize,
}

fn parse_v1_real(raw: &[u8], vlen: usize, ctx: &mut ExtractCtx) -> Result<()> {
    if raw.len() < V1_HEADER_BYTES {
        return Err(PhoenixError::InvalidInput(
            "truncated PureRef 1.x 224-byte header".into(),
        ));
    }
    // Standard PureRef 1.10 / 1.11.1 layout (vlen = 8 for "1.10").
    let counts_off = 4 + vlen;
    let total_items = u16::from_be_bytes([raw[counts_off], raw[counts_off + 1]]) as usize;
    let num_images = u16::from_be_bytes([raw[counts_off + 2], raw[counts_off + 3]]) as usize;
    if total_items > ctx.limits.max_raw_records || num_images > ctx.limits.max_raw_records {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef 1.x scene declares {total_items} items / {num_images} images, exceeding safety limit ({})",
            ctx.limits.max_raw_records
        )));
    }
    let file_length = u64::from_be_bytes([
        raw[counts_off + 4],
        raw[counts_off + 5],
        raw[counts_off + 6],
        raw[counts_off + 7],
        raw[counts_off + 8],
        raw[counts_off + 9],
        raw[counts_off + 10],
        raw[counts_off + 11],
    ]) as usize;

    let zoom = f64::from_be_bytes(raw[144..152].try_into().unwrap());
    let view_x = i32::from_be_bytes(raw[216..220].try_into().unwrap());
    let view_y = i32::from_be_bytes(raw[220..224].try_into().unwrap());
    if zoom.is_finite() && zoom > 0.0 {
        ctx.viewport = sanitize_viewport(f64::from(view_x), f64::from(view_y), zoom);
    }

    // 1. Scan embedded image block starting right after the 224-byte header (zero-copy!).
    let mut pos = V1_HEADER_BYTES;
    let mut slots: Vec<V1ImageSlot> = Vec::with_capacity(num_images.min(MAX_PREALLOC_BYTES / 16));
    let items_end_limit = if file_length >= V1_HEADER_BYTES && file_length <= raw.len() {
        file_length
    } else {
        raw.len()
    };

    while pos < items_end_limit && !looks_like_v1_item_header(raw, pos, items_end_limit) {
        if slots.len() >= ctx.limits.max_raw_records {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef 1.x image block exceeds safety limit ({} entries)",
                ctx.limits.max_raw_records
            )));
        }
        if raw[pos..].starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
            let png_len = scan_png_length(
                &raw[pos..items_end_limit],
                ctx.limits.max_single_image_bytes,
            )?;
            slots.push(V1ImageSlot::Embedded {
                start: pos,
                end: pos + png_len,
            });
            pos += png_len;
        } else if raw[pos..].starts_with(&[0xFF, 0xD8, 0xFF]) {
            let jpg_len = scan_jpeg_length(
                &raw[pos..items_end_limit],
                ctx.limits.max_single_image_bytes,
            )?;
            slots.push(V1ImageSlot::Embedded {
                start: pos,
                end: pos + jpg_len,
            });
            pos += jpg_len;
        } else if pos + 4 <= items_end_limit {
            let marker = u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]);
            if marker == u32::MAX {
                slots.push(V1ImageSlot::LinkedOnly { start: pos });
            } else {
                slots.push(V1ImageSlot::DuplicateOf {
                    start: pos,
                    orig_item_id: marker,
                });
            }
            pos += 4;
        } else {
            return Err(PhoenixError::InvalidInput(
                "truncated PureRef 1.x image block".into(),
            ));
        }
    }

    // 2. Parse item records (GraphicsImageItem / GraphicsTextItem) up to `items_end_limit`.
    let mut image_records: Vec<V1ImageRecord> = Vec::new();
    let mut note_records: Vec<V1NoteRecord> = Vec::new();
    let mut next_order = 0usize;
    let mut cursor = QtStream::new_at(raw, pos, items_end_limit);

    while cursor.remaining() >= 12 && looks_like_v1_item_header(raw, cursor.pos, items_end_limit) {
        if image_records.len() + note_records.len() + ctx.skipped.unknown_elements
            >= ctx.limits.max_raw_records
        {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef 1.x item count exceeds safety limit ({})",
                ctx.limits.max_raw_records
            )));
        }
        parse_v1_item_recursive(
            &mut cursor,
            0,
            &mut image_records,
            &mut note_records,
            &mut next_order,
            ctx,
        )?;
    }

    // 3. Parse trailing reference table (`folderLocation` + 20-byte `(id, start, end)` entries).
    let mut ref_by_item_id: HashMap<u32, usize> = HashMap::new();
    if cursor.pos < raw.len() {
        let mut tail = QtStream::new_at(raw, cursor.pos, raw.len());
        let _folder_location = tail.read_qstring(MAX_QSTRING_BYTES).ok();
        for _ in 0..image_records.len() {
            if tail.remaining() < 20 {
                break;
            }
            let item_id = tail.read_u32("v1.ref.id")?;
            let start_addr = tail.read_u64("v1.ref.start")? as usize;
            let _end_addr = tail.read_u64("v1.ref.end")?;
            ref_by_item_id.insert(item_id, start_addr);
        }
    }

    let slot_by_start: HashMap<usize, V1ImageSlot> =
        slots.iter().map(|&s| (s.start(), s)).collect();
    let mut slot_for_item: HashMap<u32, V1ImageSlot> = HashMap::new();
    for (idx, rec) in image_records.iter().enumerate() {
        if let Some(&start) = ref_by_item_id.get(&rec.id)
            && let Some(&slot) = slot_by_start.get(&start)
        {
            slot_for_item.insert(rec.id, slot);
        } else if let Some(&slot) = slots.get(idx) {
            slot_for_item.insert(rec.id, slot);
        }
    }

    // 4. Order all items by `(z, order)` and materialize only up to `limits.max_items`.
    enum V1Entry<'a> {
        Image(&'a V1ImageRecord),
        Note(&'a V1NoteRecord),
    }
    let mut ordered: Vec<(i64, usize, V1Entry<'_>)> =
        Vec::with_capacity(image_records.len() + note_records.len());
    for rec in &image_records {
        let zk = if rec.z_layer.is_finite() {
            (rec.z_layer * 1000.0).clamp(-1e12, 1e12) as i64
        } else {
            0
        };
        ordered.push((zk, rec.order, V1Entry::Image(rec)));
    }
    for rec in &note_records {
        let zk = if rec.z_layer.is_finite() {
            (rec.z_layer * 1000.0).clamp(-1e12, 1e12) as i64
        } else {
            0
        };
        ordered.push((zk, rec.order, V1Entry::Note(rec)));
    }
    ordered.sort_by_key(|&(zk, ord, _)| (zk, ord));

    // Cache extracted embedded files by `start_addr` so duplicates reuse one extracted file.
    let mut extracted_by_start: HashMap<usize, WrittenImage> = HashMap::new();

    for (_, _, entry) in ordered {
        if ctx.placed_count() >= ctx.limits.max_items {
            ctx.skipped.truncated_over_limit += 1;
            continue;
        }
        match entry {
            V1Entry::Image(rec) => {
                // Resolve duplicate references (up to 8 hops to avoid cycles).
                let mut resolved_slot = slot_for_item.get(&rec.id).copied();
                let mut hops = 0usize;
                while let Some(V1ImageSlot::DuplicateOf { orig_item_id, .. }) = resolved_slot {
                    hops += 1;
                    if hops > 8 {
                        resolved_slot = None;
                        break;
                    }
                    resolved_slot = slot_for_item.get(&orig_item_id).copied();
                }

                let (source, dims) = match resolved_slot {
                    Some(V1ImageSlot::Embedded { start, end }) => {
                        if let std::collections::hash_map::Entry::Vacant(e) =
                            extracted_by_start.entry(start)
                        {
                            let bytes = &raw[start..end];
                            match ctx.write_embedded_image(bytes, &rec.name)? {
                                Some(written) => {
                                    e.insert(written);
                                }
                                None => {
                                    ctx.skipped.invalid_images += 1;
                                    ctx.push_warning(format!(
                                        "Skipped PureRef 1.x image #{} with malformed payload",
                                        rec.id
                                    ));
                                    continue;
                                }
                            }
                        }
                        let w = &extracted_by_start[&start];
                        (PurerefImageSource::Embedded(w.path.clone()), w.natural_size)
                    }
                    Some(V1ImageSlot::LinkedOnly { .. }) | None => {
                        if rec.source.trim().is_empty() {
                            ctx.skipped.invalid_images += 1;
                            continue;
                        }
                        match validate_linked_image_path(
                            &rec.source,
                            ctx.allowed_root.as_deref(),
                            ctx.limits.max_single_image_bytes,
                        ) {
                            LinkedPathCheck::Valid(canon) => {
                                let dims = image::ImageReader::open(&canon)
                                    .ok()
                                    .and_then(|r| r.with_guessed_format().ok())
                                    .and_then(|r| r.into_dimensions().ok());
                                (PurerefImageSource::Linked(canon), dims)
                            }
                            LinkedPathCheck::Missing(missing) => {
                                ctx.skipped.missing_linked += 1;
                                ctx.push_warning(format!(
                                    "Skipped missing linked image: {missing}"
                                ));
                                continue;
                            }
                            LinkedPathCheck::Unsafe(reason) => {
                                ctx.skipped.unsafe_linked += 1;
                                ctx.push_warning(format!(
                                    "Skipped unsafe linked image path: {reason}"
                                ));
                                continue;
                            }
                        }
                    }
                    Some(V1ImageSlot::DuplicateOf { .. }) => {
                        ctx.skipped.invalid_images += 1;
                        continue;
                    }
                };

                if rec.non_rect_crop {
                    ctx.skipped.non_rectangular_crops += 1;
                    ctx.push_warning(format!(
                        "Image `{}` has a non-rectangular crop mask; imported uncropped",
                        if rec.name.trim().is_empty() {
                            "untitled"
                        } else {
                            rec.name.trim()
                        }
                    ));
                }

                let dec = decompose_qtransform(
                    rec.matrix.m11,
                    rec.matrix.m12,
                    rec.matrix.m21,
                    rec.matrix.m22,
                    rec.matrix.dx,
                    rec.matrix.dy,
                );
                let (nat_w, nat_h) = dims
                    .filter(|&(w, h)| w > 0 && h > 0)
                    .map_or((320.0, 240.0), |(w, h)| (f64::from(w), f64::from(h)));
                let name = if !rec.name.trim().is_empty() {
                    rec.name.trim().to_string()
                } else {
                    format!("pureref_image_{:04}", ctx.images.len() + 1)
                };
                ctx.images.push(PurerefImageItem {
                    name,
                    source,
                    x: clamp_coord((rec.x + dec.tx) as f32),
                    y: clamp_coord((rec.y + dec.ty) as f32),
                    width: clamp_extent((nat_w * dec.sx) as f32),
                    height: clamp_extent((nat_h * dec.sy) as f32),
                    z_index: normalize_z(rec.z_layer, ctx.placed_count()),
                    flip_h: dec.flip_h,
                    grayscale: false,
                    rotation_deg: normalize_rotation(dec.rotation_deg),
                    opacity: 1.0,
                    has_non_rectangular_crop: rec.non_rect_crop,
                });
            }
            V1Entry::Note(rec) => {
                let dec = decompose_qtransform(
                    rec.matrix.m11,
                    rec.matrix.m12,
                    rec.matrix.m21,
                    rec.matrix.m22,
                    rec.matrix.dx,
                    rec.matrix.dy,
                );
                ctx.ingest_note_record(
                    &rec.text,
                    rec.x + dec.tx,
                    rec.y + dec.ty,
                    f64::from(DEFAULT_NOTE_WIDTH) * dec.sx,
                    f64::from(DEFAULT_NOTE_HEIGHT) * dec.sy,
                    rec.z_layer,
                    dec.rotation_deg,
                    rec.opacity,
                );
            }
        }
    }

    if ctx.skipped.truncated_over_limit > 0 {
        ctx.push_warning(format!(
            "Truncated {} item(s) beyond board limit ({})",
            ctx.skipped.truncated_over_limit, ctx.limits.max_items
        ));
    }

    Ok(())
}

fn looks_like_v1_item_header(raw: &[u8], pos: usize, limit: usize) -> bool {
    if pos + 12 > limit {
        return false;
    }
    let end_addr = u64::from_be_bytes([
        raw[pos],
        raw[pos + 1],
        raw[pos + 2],
        raw[pos + 3],
        raw[pos + 4],
        raw[pos + 5],
        raw[pos + 6],
        raw[pos + 7],
    ]);
    let type_len =
        u32::from_be_bytes([raw[pos + 8], raw[pos + 9], raw[pos + 10], raw[pos + 11]]) as usize;
    if !(8..=128).contains(&type_len) || !type_len.is_multiple_of(2) {
        return false;
    }
    let Ok(end_usize) = usize::try_from(end_addr) else {
        return false;
    };
    if end_usize <= pos + 12 + type_len || end_usize > limit {
        return false;
    }
    let type_str = decode_utf16be(&raw[pos + 12..pos + 12 + type_len]);
    type_str == "GraphicsImageItem"
        || type_str == "GraphicsTextItem"
        || (type_str.starts_with("Graphics") && type_str.ends_with("Item"))
}

fn parse_v1_item_recursive(
    cursor: &mut QtStream<'_>,
    depth: usize,
    image_records: &mut Vec<V1ImageRecord>,
    note_records: &mut Vec<V1NoteRecord>,
    next_order: &mut usize,
    ctx: &mut ExtractCtx,
) -> Result<()> {
    if depth >= MAX_HIERARCHY_DEPTH {
        return Err(PhoenixError::InvalidInput(
            "PureRef 1.x item nesting exceeds maximum depth".into(),
        ));
    }
    let item_start = cursor.pos;
    let end_addr = cursor.read_u64("v1.item.end_addr")?;
    let end_usize = usize::try_from(end_addr)
        .map_err(|_| PhoenixError::InvalidInput("invalid PureRef 1.x item end_address".into()))?;
    if end_usize <= item_start + 12 || end_usize > cursor.end {
        return Err(PhoenixError::InvalidInput(format!(
            "out-of-bounds PureRef 1.x item end_address ({end_usize})"
        )));
    }
    let type_name = cursor.read_qstring(128)?.unwrap_or_default();

    let mut num_children = 0u32;
    if type_name == "GraphicsImageItem" {
        // Optional 4-byte 0 marker (`bruteForceLoaded`).
        let mut brute_force_loaded = false;
        if cursor.pos + 4 <= end_usize && cursor.peek_u32() == Some(0) {
            let _ = cursor.read_u32("v1.img.brute_force")?;
            brute_force_loaded = true;
        }
        let source = cursor.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
        let name = if brute_force_loaded {
            String::new()
        } else {
            cursor.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default()
        };
        cursor.skip_bytes(8, "v1.img.pad1")?;
        let matrix = cursor.read_v1_matrix()?;
        let x = cursor.read_f64("v1.img.x")?;
        let y = cursor.read_f64("v1.img.y")?;
        cursor.skip_bytes(8, "v1.img.pad2")?;
        let id = cursor.read_u32("v1.img.id")?;
        let z_layer = cursor.read_f64("v1.img.z")?;
        let _matrix_before_crop = cursor.read_v1_matrix()?;
        let _crop_x = cursor.read_f64("v1.img.crop_x")?;
        let _crop_y = cursor.read_f64("v1.img.crop_y")?;
        let _crop_scale = cursor.read_f64("v1.img.crop_scale")?;
        let point_count = cursor.read_u32("v1.img.point_count")? as usize;
        let pts_bytes = point_count.checked_mul(20).ok_or_else(|| {
            PhoenixError::InvalidInput("overflow in PureRef 1.x crop points".into())
        })?;
        if cursor
            .pos
            .checked_add(pts_bytes)
            .is_none_or(|e| e > end_usize)
        {
            return Err(PhoenixError::InvalidInput(
                "truncated PureRef 1.x crop points".into(),
            ));
        }
        // Standard rectangular crop uses 0 or 5 points (4 corners + closing point).
        let non_rect_crop = point_count > 5;
        cursor.skip_bytes(pts_bytes, "v1.img.crop_points")?;
        if cursor.pos + 25 <= end_usize {
            cursor.skip_bytes(21, "v1.img.tail")?;
            num_children = cursor.read_u32("v1.img.children")?;
        }
        let order = *next_order;
        *next_order += 1;
        image_records.push(V1ImageRecord {
            id,
            name,
            source,
            matrix,
            x,
            y,
            z_layer,
            non_rect_crop,
            order,
        });
    } else if type_name == "GraphicsTextItem" {
        let text = cursor.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
        let matrix = cursor.read_v1_matrix()?;
        let x = cursor.read_f64("v1.text.x")?;
        let y = cursor.read_f64("v1.text.y")?;
        cursor.skip_bytes(8, "v1.text.pad1")?;
        let _id = cursor.read_u32("v1.text.id")?;
        let z_layer = cursor.read_f64("v1.text.z")?;
        // Foreground color: 1-byte spec + u16 opacity + 3*u16 channels + 2-byte pad (11 bytes)
        let _fg_spec = cursor.read_u8("v1.text.fg_spec")?;
        let fg_opacity_u16 = cursor.read_u16("v1.text.fg_opacity")?;
        cursor.skip_bytes(6, "v1.text.fg_rgb")?;
        cursor.skip_bytes(2, "v1.text.fg_pad")?;
        // Background color: 1-byte spec + u16 opacity + 3*u16 channels (9 bytes)
        if cursor.pos + 9 <= end_usize {
            cursor.skip_bytes(9, "v1.text.bg_color")?;
        }
        if cursor.pos + 6 <= end_usize {
            cursor.skip_bytes(2, "v1.text.bg_pad")?;
            num_children = cursor.read_u32("v1.text.children")?;
        }
        let opacity = if fg_opacity_u16 == 0 {
            1.0
        } else {
            f64::from(fg_opacity_u16) / f64::from(u16::MAX)
        };
        let order = *next_order;
        *next_order += 1;
        note_records.push(V1NoteRecord {
            text,
            matrix,
            x,
            y,
            z_layer,
            opacity,
            order,
        });
    } else {
        ctx.skipped.unknown_elements += 1;
        ctx.push_warning(format!("Skipped unknown PureRef 1.x item `{type_name}`"));
    }

    // Zero-copy jump directly to `end_address`.
    cursor.pos = end_usize;

    if num_children as usize > ctx.limits.max_raw_records {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef 1.x item declares {num_children} children, exceeding safety limit"
        )));
    }
    for _ in 0..num_children {
        parse_v1_item_recursive(
            cursor,
            depth + 1,
            image_records,
            note_records,
            next_order,
            ctx,
        )?;
    }
    Ok(())
}

/// Walks PNG chunks strictly (`len: u32 BE`, `type: [u8; 4]`, `data`, `crc: 4`) up to `IEND`
/// without scanning raw compressed IDAT payloads.
fn scan_png_length(slice: &[u8], max_bytes: u64) -> Result<usize> {
    if slice.len() < 8 || &slice[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err(PhoenixError::InvalidInput("invalid PNG signature".into()));
    }
    let mut off = 8usize;
    loop {
        if off + 12 > slice.len() {
            return Err(PhoenixError::InvalidInput(
                "truncated embedded PNG in PureRef 1.x scene".into(),
            ));
        }
        let chunk_len =
            u32::from_be_bytes([slice[off], slice[off + 1], slice[off + 2], slice[off + 3]])
                as usize;
        let chunk_type = &slice[off + 4..off + 8];
        let next = off
            .checked_add(12)
            .and_then(|v| v.checked_add(chunk_len))
            .ok_or_else(|| PhoenixError::InvalidInput("PNG chunk length overflow".into()))?;
        if next as u64 > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "embedded PNG exceeds maximum single-image size ({max_bytes} bytes)"
            )));
        }
        if next > slice.len() {
            return Err(PhoenixError::InvalidInput(
                "truncated embedded PNG chunk in PureRef 1.x scene".into(),
            ));
        }
        off = next;
        if chunk_type == b"IEND" {
            return Ok(off);
        }
    }
}

/// Scans an embedded JPEG image from `SOI` (`FF D8`) through `EOI` (`FF D9`) bounded by `max_bytes`.
fn scan_jpeg_length(slice: &[u8], max_bytes: u64) -> Result<usize> {
    if slice.len() < 4 || slice[0] != 0xFF || slice[1] != 0xD8 {
        return Err(PhoenixError::InvalidInput("invalid JPEG signature".into()));
    }
    let mut off = 2usize;
    while off + 1 < slice.len() {
        if off as u64 > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "embedded JPEG exceeds maximum single-image size ({max_bytes} bytes)"
            )));
        }
        if slice[off] != 0xFF {
            off += 1;
            continue;
        }
        while off < slice.len() && slice[off] == 0xFF {
            off += 1;
        }
        if off >= slice.len() {
            break;
        }
        let marker = slice[off];
        off += 1;
        if marker == 0xD9 {
            return Ok(off);
        }
        if marker == 0x00 || (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if off + 2 > slice.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([slice[off], slice[off + 1]]) as usize;
        if seg_len < 2 || off + seg_len > slice.len() {
            break;
        }
        off += seg_len;
        if marker == 0xDA {
            // Start of Scan: advance until unescaped `FF D9`.
            while off + 1 < slice.len() {
                if off as u64 > max_bytes {
                    return Err(PhoenixError::InvalidInput(format!(
                        "embedded JPEG exceeds maximum single-image size ({max_bytes} bytes)"
                    )));
                }
                if slice[off] == 0xFF && slice[off + 1] == 0xD9 {
                    return Ok(off + 2);
                }
                off += 1;
            }
            break;
        }
    }
    Err(PhoenixError::InvalidInput(
        "truncated embedded JPEG in PureRef 1.x scene".into(),
    ))
}

// ── Extraction Context & Normalization ───────────────────────────────────────────────────────

struct ExtractCtx {
    root: PathBuf,
    allowed_root: Option<PathBuf>,
    limits: PurerefLimits,
    total_extracted_bytes: u64,
    next_image_seq: usize,
    images: Vec<PurerefImageItem>,
    notes: Vec<PurerefNoteItem>,
    skipped: PurerefSkipped,
    warnings: Vec<String>,
    background_hex: Option<String>,
    viewport: Option<(f32, f32, f32)>,
}

struct WrittenImage {
    path: PathBuf,
    natural_size: Option<(u32, u32)>,
}

impl ExtractCtx {
    fn placed_count(&self) -> usize {
        self.images.len() + self.notes.len()
    }

    fn push_warning(&mut self, msg: String) {
        if self.warnings.len() < 64 {
            self.warnings.push(msg);
        }
    }

    fn write_embedded_image(
        &mut self,
        raw_payload: &[u8],
        hint_name: &str,
    ) -> Result<Option<WrittenImage>> {
        if raw_payload.is_empty() {
            return Ok(None);
        }
        let Some((img_bytes, ext)) = decode_embedded_image_payload(raw_payload, &self.limits)?
        else {
            return Ok(None);
        };
        if img_bytes.len() as u64 > self.limits.max_single_image_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "embedded image exceeds maximum single-image size ({} bytes)",
                self.limits.max_single_image_bytes
            )));
        }
        let new_total = self
            .total_extracted_bytes
            .saturating_add(img_bytes.len() as u64);
        if new_total > self.limits.max_total_extracted_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "total extracted images exceed limit ({} bytes)",
                self.limits.max_total_extracted_bytes
            )));
        }

        let natural_size = probe_dimensions_from_bytes(&img_bytes);
        let seq = self.next_image_seq;
        self.next_image_seq += 1;

        let stem = sanitize_image_stem(hint_name, seq);
        let file_name = format!("{stem}_{seq:04}.{ext}");
        let dest = self.root.join(&file_name);
        let mut out = File::create(&dest)?;
        out.write_all(&img_bytes)?;
        self.total_extracted_bytes = new_total;

        Ok(Some(WrittenImage {
            path: dest,
            natural_size,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_note_record(
        &mut self,
        raw_text: &str,
        pos_x: f64,
        pos_y: f64,
        width: f64,
        height: f64,
        z_val: f64,
        rotation_deg: f64,
        opacity: f64,
    ) {
        let plain = strip_simple_html(raw_text);
        let Some(mut text) = sanitize_board_note(&plain) else {
            return;
        };
        if text.chars().count() > self.limits.max_note_chars {
            text = text.chars().take(self.limits.max_note_chars).collect();
        }
        let w = if width.is_finite() && width > 0.0 {
            clamp_extent(width as f32)
        } else {
            DEFAULT_NOTE_WIDTH
        };
        let h = if height.is_finite() && height > 0.0 {
            clamp_extent(height as f32)
        } else {
            DEFAULT_NOTE_HEIGHT
        };
        self.notes.push(PurerefNoteItem {
            text,
            x: clamp_coord(pos_x as f32),
            y: clamp_coord(pos_y as f32),
            width: w,
            height: h,
            z_index: normalize_z(z_val, self.placed_count()),
            rotation_deg: normalize_rotation(rotation_deg),
            opacity: clamp_opacity(opacity),
        });
    }
}

// ── Qt QDataStream Big-Endian Reader ─────────────────────────────────────────────────────────

struct QtStream<'a> {
    data: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> QtStream<'a> {
    fn new_at(data: &'a [u8], pos: usize, end: usize) -> Self {
        let clamped_end = end.min(data.len());
        Self {
            data,
            pos: pos.min(clamped_end),
            end: clamped_end,
        }
    }

    fn remaining(&self) -> usize {
        self.end.saturating_sub(self.pos)
    }

    fn peek_u32(&self) -> Option<u32> {
        if self.pos + 4 > self.end {
            return None;
        }
        Some(u32::from_be_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]))
    }

    fn skip_bytes(&mut self, len: usize, field: &str) -> Result<()> {
        let next = self.pos.checked_add(len).ok_or_else(|| {
            PhoenixError::InvalidInput(format!("truncated PureRef field `{field}`"))
        })?;
        if next > self.end {
            return Err(PhoenixError::InvalidInput(format!(
                "truncated PureRef field `{field}` (needed {len} bytes, {} remaining)",
                self.remaining()
            )));
        }
        self.pos = next;
        Ok(())
    }

    fn read_bytes(&mut self, len: usize, field: &str) -> Result<&'a [u8]> {
        let start = self.pos;
        self.skip_bytes(len, field)?;
        Ok(&self.data[start..self.pos])
    }

    fn read_u8(&mut self, field: &str) -> Result<u8> {
        Ok(self.read_bytes(1, field)?[0])
    }

    fn read_u16(&mut self, field: &str) -> Result<u16> {
        let b = self.read_bytes(2, field)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self, field: &str) -> Result<u32> {
        let b = self.read_bytes(4, field)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self, field: &str) -> Result<u64> {
        let b = self.read_bytes(8, field)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_f64(&mut self, field: &str) -> Result<f64> {
        let b = self.read_bytes(8, field)?;
        Ok(f64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// Reads a Qt `QString` (`u32` BE byte length of UTF-16BE units; `0xFFFF_FFFF` denotes null).
    fn read_qstring(&mut self, max_bytes: u64) -> Result<Option<String>> {
        let len = self.read_u32("QString.len")?;
        if len == u32::MAX {
            return Ok(None);
        }
        if u64::from(len) > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef QString declares {len} bytes, exceeding limit ({max_bytes} bytes)"
            )));
        }
        if !len.is_multiple_of(2) {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef QString has odd UTF-16 byte length ({len})"
            )));
        }
        let raw = self.read_bytes(len as usize, "QString.utf16")?;
        Ok(Some(decode_utf16be(raw)))
    }

    /// Reads a PureRef 1.x 48-byte 2x2 matrix (`m11, m12, pad8, m21, m22, pad8`).
    fn read_v1_matrix(&mut self) -> Result<Affine2D> {
        let m11 = self.read_f64("v1.matrix.m11")?;
        let m12 = self.read_f64("v1.matrix.m12")?;
        self.skip_bytes(8, "v1.matrix.pad1")?;
        let m21 = self.read_f64("v1.matrix.m21")?;
        let m22 = self.read_f64("v1.matrix.m22")?;
        self.skip_bytes(8, "v1.matrix.pad2")?;
        Ok(Affine2D {
            m11,
            m12,
            m21,
            m22,
            dx: 0.0,
            dy: 0.0,
        })
    }
}

/// Decomposed 2D affine properties from a Qt `QTransform`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecomposedTransform {
    pub tx: f64,
    pub ty: f64,
    pub sx: f64,
    pub sy: f64,
    pub rotation_deg: f64,
    pub flip_h: bool,
}

/// Decomposes a Qt row-vector 2D affine `QTransform` matrix into translation, positive scales,
/// clockwise rotation in degrees, and horizontal mirror (`flip_h`).
pub fn decompose_qtransform(
    m11: f64,
    m12: f64,
    m21: f64,
    m22: f64,
    m31: f64,
    m32: f64,
) -> DecomposedTransform {
    if ![m11, m12, m21, m22, m31, m32].iter().all(|v| v.is_finite()) {
        return DecomposedTransform {
            tx: 0.0,
            ty: 0.0,
            sx: 1.0,
            sy: 1.0,
            rotation_deg: 0.0,
            flip_h: false,
        };
    }
    let det = m11 * m22 - m12 * m21;
    let flip_h = det < 0.0;
    let sx = m11.hypot(m12);
    let sy = m21.hypot(m22);
    let sx = if sx > 1e-6 { sx } else { 1.0 };
    let sy = if sy > 1e-6 { sy } else { 1.0 };

    // For Qt row-vector `scale(±sx, sy) * rotate(θ)`:
    //   m21 = -sy * sin(θ), m22 = sy * cos(θ) => atan2(-m21, m22) == θ for both flipped & unflipped.
    let rotation_deg = (-m21).atan2(m22).to_degrees();
    DecomposedTransform {
        tx: m31,
        ty: m32,
        sx,
        sy,
        rotation_deg,
        flip_h,
    }
}

// ── Bounded Qt qUncompress (Zip-Bomb & Trailing-Padding Proof) ───────────────────────────────

/// Decompresses a Qt `qCompress` block (4-byte big-endian uncompressed length + RFC 1950 zlib
/// stream) with strict pre-allocation capping, streaming `Read::take`, and expansion-ratio checks
/// computed against actual compressed bytes consumed (`decoder.total_in()`), preventing bypasses
/// via trailing zero padding.
pub fn quncompress_bounded(data: &[u8], max_bytes: u64, max_ratio: u64) -> Result<Vec<u8>> {
    if data.len() < 6 {
        return Err(PhoenixError::InvalidInput(
            "truncated PureRef qCompress block".into(),
        ));
    }
    let declared_len = u64::from(u32::from_be_bytes([data[0], data[1], data[2], data[3]]));
    if declared_len > max_bytes {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef compressed block declares {declared_len} uncompressed bytes, exceeding limit ({max_bytes} bytes)"
        )));
    }
    let compressed = &data[4..];
    if !looks_like_zlib_header(compressed) {
        return Err(PhoenixError::InvalidInput(
            "invalid zlib header in PureRef compressed block".into(),
        ));
    }

    let decoder = ZlibDecoder::new(Cursor::new(compressed));
    let mut limited = decoder.take(max_bytes.saturating_add(1));

    let init_cap = (declared_len as usize).min(MAX_PREALLOC_BYTES);
    let mut out = Vec::with_capacity(init_cap);
    let mut buf = [0u8; 32 * 1024];

    loop {
        let n = limited.read(&mut buf).map_err(|e| {
            PhoenixError::InvalidInput(format!("corrupt zlib stream in PureRef scene: {e}"))
        })?;
        if n == 0 {
            break;
        }
        let next_total = (out.len() as u64).saturating_add(n as u64);
        if next_total > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef compressed stream exceeds maximum uncompressed size ({max_bytes} bytes)"
            )));
        }
        // Check ratio against actual compressed bytes consumed, NEVER `compressed.len()`, so
        // appending trailing padding bytes cannot mask a zip bomb.
        let consumed = limited.get_ref().total_in().max(1);
        if max_ratio > 0
            && next_total > RATIO_CHECK_FLOOR_BYTES
            && next_total > consumed.saturating_mul(max_ratio)
        {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef compressed stream exceeds maximum decompression ratio ({max_ratio}x)"
            )));
        }
        out.extend_from_slice(&buf[..n]);
    }

    let inner = limited.into_inner();
    if inner.total_in() == 0 && declared_len > 0 {
        return Err(PhoenixError::InvalidInput(
            "empty or corrupt zlib stream in PureRef scene".into(),
        ));
    }

    Ok(out)
}

fn looks_like_zlib_header(bytes: &[u8]) -> bool {
    if bytes.len() < 2 {
        return false;
    }
    let cmf = bytes[0];
    let flg = bytes[1];
    let cm = cmf & 0x0F;
    let cinfo = (cmf >> 4) & 0x0F;
    let fdict = (flg >> 5) & 0x01;
    cm == 8 && cinfo <= 7 && fdict == 0 && ((u16::from(cmf) << 8) | u16::from(flg)) % 31 == 0
}

// ── Image Payload Extraction & Strict Magic Detection ────────────────────────────────────────

/// Decodes an embedded image payload into borrowed/owned bytes + canonical extension.
///
/// Supports:
/// - Direct encoded images (PNG, JPEG, WebP, GIF, strict BMP, TIFF, AVIF, HEIC)
/// - Qt `QDataStream << QImage` non-null marker (`0x0000_0001` followed by PNG/BMP/JPEG)
/// - `qCompress`-wrapped image payloads (4-byte BE length + zlib stream)
type DecodedImagePayload<'a> = (std::borrow::Cow<'a, [u8]>, &'static str);

fn decode_embedded_image_payload<'a>(
    payload: &'a [u8],
    limits: &PurerefLimits,
) -> Result<Option<DecodedImagePayload<'a>>> {
    if let Some(ext) = detect_image_ext(payload) {
        return Ok(Some((std::borrow::Cow::Borrowed(payload), ext)));
    }
    if payload.len() > 8 && payload[..4] == [0, 0, 0, 1] {
        let rest = &payload[4..];
        if let Some(ext) = detect_image_ext(rest) {
            return Ok(Some((std::borrow::Cow::Borrowed(rest), ext)));
        }
    }
    if payload.len() >= 6 && looks_like_zlib_header(&payload[4..]) {
        let inflated = quncompress_bounded(
            payload,
            limits.max_single_image_bytes,
            limits.max_decompression_ratio,
        )?;
        if let Some(ext) = detect_image_ext(&inflated) {
            return Ok(Some((std::borrow::Cow::Owned(inflated), ext)));
        }
        if inflated.len() > 8 && inflated[..4] == [0, 0, 0, 1] {
            let rest = &inflated[4..];
            if let Some(ext) = detect_image_ext(rest) {
                return Ok(Some((std::borrow::Cow::Owned(rest.to_vec()), ext)));
            }
        }
    }
    Ok(None)
}

/// Detects an image file extension from magic header bytes.
///
/// BMP detection requires at least 26 bytes and a valid DIB header size
/// (`12 | 40 | 52 | 56 | 108 | 124`) so arbitrary files starting with `"BM"` are never
/// misclassified as BMP.
pub fn detect_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("jpg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 26 && &bytes[..2] == b"BM" {
        let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
        if matches!(dib_size, 12 | 40 | 52 | 56 | 108 | 124) {
            return Some("bmp");
        }
    }
    if bytes.len() >= 4
        && (&bytes[..4] == b"II*\0" || &bytes[..4] == b"MM\0*" || &bytes[..4] == b"II+\0")
    {
        return Some("tif");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"avif" || brand == b"avis" {
            return Some("avif");
        }
        if matches!(brand, b"heic" | b"heix" | b"hevc" | b"mif1" | b"msf1") {
            return Some("heic");
        }
    }
    None
}

fn probe_dimensions_from_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

// ── Linked Local Path Security Validation ────────────────────────────────────────────────────

enum LinkedPathCheck {
    Valid(PathBuf),
    Missing(String),
    Unsafe(String),
}

/// Validates a linked local image path strictly:
/// 1. Rejects empty paths, NUL/control characters, relative paths, and `..` traversal.
/// 2. Requires a canonical `allowed_root` (the `.pur` file's parent directory) so untrusted
///    `.pur` scenes cannot exfiltrate arbitrary files outside the board's directory tree.
/// 3. Walks every ancestor component from `allowed_root` down to the leaf file with
///    `symlink_metadata` / `require_plain`, rejecting ANY symlink or Windows reparse point.
/// 4. Verifies the canonical path stays inside `allowed_root`, is a regular file within
///    `max_bytes`, has a supported image file extension (blocking `evil.pur`/`evil.eaglepack`),
///    and matches valid image magic bytes.
fn validate_linked_image_path(
    raw: &str,
    allowed_root: Option<&Path>,
    max_bytes: u64,
) -> LinkedPathCheck {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return LinkedPathCheck::Missing("(empty)".into());
    }
    if trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return LinkedPathCheck::Unsafe("contains NUL or control characters".into());
    }
    for seg in trimmed.split(['/', '\\']) {
        if seg == ".." {
            return LinkedPathCheck::Unsafe(format!("relative traversal (`..`) in `{trimmed}`"));
        }
    }

    let Some(canon_root) = allowed_root else {
        return LinkedPathCheck::Unsafe(format!(
            "linked path rejected without an approved board root (`{trimmed}`)"
        ));
    };

    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return LinkedPathCheck::Unsafe(format!("non-absolute linked path `{trimmed}`"));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return LinkedPathCheck::Unsafe(format!("parent traversal in `{trimmed}`"));
    }

    // Require an allowlisted image extension BEFORE touching disk so `.pur`/`.eaglepack`/`.txt`
    // can never be treated as linked images even with spoofed PNG magic bytes.
    let ext_ok = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ALLOWED_LINKED_IMAGE_EXTS
            .iter()
            .any(|&a| e.eq_ignore_ascii_case(a))
    });
    if !ext_ok {
        return LinkedPathCheck::Unsafe(format!("unsupported linked file extension (`{trimmed}`)"));
    }

    // Check whether the file exists before walking ancestors so missing files inside the board
    // root report cleanly as `Missing` while symlinks/out-of-root paths report as `Unsafe`.
    let sym_meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Still check whether a parent directory was outside root or a symlink.
            if let Some(parent) = path.parent()
                && let Ok(canon_parent) = std::fs::canonicalize(parent)
                && !canon_parent.starts_with(canon_root)
            {
                return LinkedPathCheck::Unsafe(format!(
                    "linked path outside board directory (`{trimmed}`)"
                ));
            }
            return LinkedPathCheck::Missing(trimmed.to_string());
        }
        Err(e) => {
            return LinkedPathCheck::Unsafe(format!("cannot stat `{trimmed}`: {e}"));
        }
    };

    // Walk EVERY ancestor component of `path` from root to leaf checking for symlinks / reparse
    // points. On platforms where an OS ancestor above `canon_root` is a symlink (e.g. macOS
    // `/var` -> `/private/var`), if the path starts with `canon_root` we walk from `canon_root`
    // down to leaf; otherwise we walk the full path and reject any symlink component!
    let (walk_base, rel_suffix) = match path.strip_prefix(canon_root) {
        Ok(rel) => (canon_root.to_path_buf(), rel.to_path_buf()),
        Err(_) => {
            // Also check if an OS-level symlink prefix resolves to `canon_root` (e.g. `/var/...`
            // vs `/private/var/...`), while still rejecting ANY symlink at or below `canon_root`.
            let mut probe = PathBuf::new();
            let mut matched_root_prefix: Option<PathBuf> = None;
            for comp in path.components() {
                probe.push(comp);
                if let Ok(cp) = std::fs::canonicalize(&probe)
                    && cp == canon_root
                {
                    matched_root_prefix = Some(probe.clone());
                    break;
                }
            }
            match matched_root_prefix.and_then(|pfx| {
                path.strip_prefix(&pfx)
                    .ok()
                    .map(|rel| (pfx, rel.to_path_buf()))
            }) {
                Some((pfx, rel)) => (pfx, rel),
                None => {
                    return LinkedPathCheck::Unsafe(format!(
                        "linked path outside board directory (`{trimmed}`)"
                    ));
                }
            }
        }
    };

    let mut cur = walk_base;
    for comp in rel_suffix.components() {
        let Component::Normal(part) = comp else {
            return LinkedPathCheck::Unsafe(format!(
                "non-normal component in linked path (`{trimmed}`)"
            ));
        };
        cur.push(part);
        let cmeta = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return LinkedPathCheck::Missing(trimmed.to_string());
            }
            Err(e) => {
                return LinkedPathCheck::Unsafe(format!("cannot inspect `{trimmed}`: {e}"));
            }
        };
        if phoenix_db::layout::require_plain(&cur).is_err() || cmeta.file_type().is_symlink() {
            return LinkedPathCheck::Unsafe(format!(
                "symlink component rejected (`{}` in `{trimmed}`)",
                cur.display()
            ));
        }
    }

    if !sym_meta.is_file() {
        return LinkedPathCheck::Unsafe(format!("not a regular file (`{trimmed}`)"));
    }
    if sym_meta.len() == 0 {
        return LinkedPathCheck::Unsafe(format!("empty file (`{trimmed}`)"));
    }
    if sym_meta.len() > max_bytes {
        return LinkedPathCheck::Unsafe(format!(
            "linked image exceeds size limit ({max_bytes} bytes): `{trimmed}`"
        ));
    }

    let canon = match std::fs::canonicalize(path) {
        Ok(c) => c,
        Err(e) => {
            return LinkedPathCheck::Unsafe(format!("cannot canonicalize `{trimmed}`: {e}"));
        }
    };
    if !canon.starts_with(canon_root) {
        return LinkedPathCheck::Unsafe(format!(
            "canonical linked path escapes board directory (`{trimmed}`)"
        ));
    }
    let Ok(meta) = std::fs::metadata(&canon) else {
        return LinkedPathCheck::Missing(trimmed.to_string());
    };
    if !meta.is_file() {
        return LinkedPathCheck::Unsafe(format!(
            "canonical target is not a regular file: `{trimmed}`"
        ));
    }

    // Verify image magic header (32 bytes covers PNG/JPEG/WebP/GIF/strict BMP/TIFF/AVIF/HEIC).
    let mut header = [0u8; 32];
    let n = match File::open(&canon).and_then(|mut f| f.read(&mut header)) {
        Ok(n) => n,
        Err(e) => {
            return LinkedPathCheck::Unsafe(format!("cannot read `{trimmed}`: {e}"));
        }
    };
    if detect_image_ext(&header[..n]).is_none() {
        return LinkedPathCheck::Unsafe(format!("not a supported image file (`{trimmed}`)"));
    }

    LinkedPathCheck::Valid(canon)
}

// ── Small Pure Helpers ───────────────────────────────────────────────────────────────────────

fn decode_utf16be(raw: &[u8]) -> String {
    let mut units = Vec::with_capacity((raw.len() / 2).min(MAX_PREALLOC_BYTES / 2));
    for &pair in raw.as_chunks::<2>().0 {
        units.push(u16::from_be_bytes(pair));
    }
    String::from_utf16_lossy(&units)
}

fn parse_version_triple(s: &str) -> Option<(u16, u16, u16)> {
    let trimmed = s.trim();
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u16>().ok()?;
    let minor = parts.next()?.parse::<u16>().ok()?;
    let patch = parts
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(0);
    Some((major, minor, patch))
}

fn read_bounded(reader: impl Read, max_bytes: u64) -> Result<Vec<u8>> {
    let mut limited = reader.take(max_bytes.saturating_add(1));
    let mut out = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if (out.len() as u64).saturating_add(n as u64) > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef scene exceeds maximum size ({max_bytes} bytes)"
            )));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn create_private_tempdir_in(parent: Option<&Path>) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("suzaku-pureref-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    match parent {
        Some(dir) => Ok(builder.tempdir_in(dir)?),
        None => Ok(builder.tempdir()?),
    }
}

fn sanitize_image_stem(raw: &str, seq: usize) -> String {
    let base = Path::new(raw)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(raw);
    let cleaned = sanitize_filename(base).unwrap_or_default();
    let ascii_safe: String = cleaned
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(48)
        .collect();
    if ascii_safe.is_empty() {
        format!("pureref_img_{seq:04}")
    } else {
        ascii_safe
    }
}

fn clamp_coord(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-MAX_COORD_ABS, MAX_COORD_ABS)
    } else {
        0.0
    }
}

fn clamp_extent(v: f32) -> f32 {
    if v.is_finite() {
        v.abs().clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT)
    } else {
        240.0
    }
}

fn clamp_opacity(v: f64) -> f32 {
    if v.is_finite() {
        (v as f32).clamp(MIN_PUREREF_OPACITY, 1.0)
    } else {
        1.0
    }
}

fn normalize_rotation(deg: f64) -> f32 {
    if !deg.is_finite() {
        return 0.0;
    }
    let norm = deg.rem_euclid(360.0);
    let rounded = if (norm - 360.0).abs() < 1e-4 || norm.abs() < 1e-4 {
        0.0
    } else {
        norm
    };
    rounded as f32
}

fn normalize_z(z: f64, fallback_order: usize) -> i32 {
    if !z.is_finite() {
        return (fallback_order + 1).min(i32::MAX as usize) as i32;
    }
    let clamped = z.round().clamp(-1_000_000.0, 1_000_000.0);
    clamped as i32
}

fn sanitize_viewport(vx: f64, vy: f64, vz: f64) -> Option<(f32, f32, f32)> {
    if !vx.is_finite() || !vy.is_finite() || !vz.is_finite() {
        return None;
    }
    let zoom = (vz as f32).clamp(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM);
    Some((clamp_coord(vx as f32), clamp_coord(vy as f32), zoom))
}

/// Strips simple Qt rich-text HTML markup (`<p>`, `<br>`, `<span>`, etc.) into readable plain
/// text while preserving line breaks and common HTML entities.
fn strip_simple_html(raw: &str) -> String {
    if !raw.contains('<') || !raw.contains('>') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut tag = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                if tag.len() < 32 {
                    tag.push(tc);
                }
            }
            let lower = tag.trim().to_ascii_lowercase();
            let name = lower.split_whitespace().next().unwrap_or("");
            if matches!(name, "br" | "br/" | "/p" | "/div" | "/li")
                && !out.ends_with('\n')
                && !out.is_empty()
            {
                out.push('\n');
            }
        } else {
            out.push(c);
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .trim_end_matches('\n')
        .to_string()
}

// ── Real PureRef 1.x & 2.x Synthetic Fixture Builders (for unit & desktop tests) ─────────────

/// Real-format PureRef 1.x (1.10 / 1.11.1) and PureRef 2.x (2.1 relocated-header SQLite)
/// fixture builders used by unit and integration tests.
#[doc(hidden)]
pub mod fixture {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use rusqlite::{Connection, params};

    use super::V1_HEADER_BYTES;

    /// Qt `QMetaType::QTransform` (81).
    const QT_TRANSFORM_TYPE: u32 = 81;
    /// Qt `QMetaType::QColor` (67).
    const QT_COLOR_TYPE: u32 = 67;

    /// Encodes `payload` into a Qt `qCompress` block (4-byte BE uncompressed length + zlib stream).
    pub fn qcompress(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() / 2 + 16);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload).expect("zlib encode");
        out.extend_from_slice(&enc.finish().expect("zlib finish"));
        out
    }

    pub fn write_qstring(buf: &mut Vec<u8>, s: &str) {
        let units: Vec<u16> = s.encode_utf16().collect();
        let byte_len = (units.len() * 2) as u32;
        buf.extend_from_slice(&byte_len.to_be_bytes());
        for u in units {
            buf.extend_from_slice(&u.to_be_bytes());
        }
    }

    /// Encodes a Qt `QVariant(QTransform)` as latin-1 TEXT (matching real PureRef 2.x SQLite).
    pub fn pack_qvariant_transform(
        sx: f64,
        sy: f64,
        rot_deg: f64,
        flip_h: bool,
        tx: f64,
        ty: f64,
    ) -> String {
        let rad = rot_deg.to_radians();
        let cos = rad.cos();
        let sin = rad.sin();
        let signed_sx = if flip_h { -sx } else { sx };
        let m11 = signed_sx * cos;
        let m12 = signed_sx * sin;
        let m21 = -sy * sin;
        let m22 = sy * cos;
        let mut raw = Vec::with_capacity(77);
        raw.extend_from_slice(&QT_TRANSFORM_TYPE.to_be_bytes());
        raw.push(0); // not null
        for v in [m11, m12, 0.0, m21, m22, 0.0, tx, ty, 1.0] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        raw.into_iter().map(char::from).collect()
    }

    /// Encodes a Qt `QVariant(QColor)` as latin-1 TEXT.
    pub fn pack_qvariant_color(r: u8, g: u8, b: u8) -> String {
        let mut raw = Vec::with_capacity(16);
        raw.extend_from_slice(&QT_COLOR_TYPE.to_be_bytes());
        raw.push(0); // not null
        raw.push(1); // QColor::Rgb
        raw.extend_from_slice(&u16::MAX.to_be_bytes()); // alpha
        raw.extend_from_slice(&(u16::from(r) * 257).to_be_bytes());
        raw.extend_from_slice(&(u16::from(g) * 257).to_be_bytes());
        raw.extend_from_slice(&(u16::from(b) * 257).to_be_bytes());
        raw.extend_from_slice(&0u16.to_be_bytes()); // pad
        raw.into_iter().map(char::from).collect()
    }

    fn write_v1_matrix(buf: &mut Vec<u8>, sx: f64, sy: f64, rot_deg: f64, flip_h: bool) {
        let rad = rot_deg.to_radians();
        let cos = rad.cos();
        let sin = rad.sin();
        let signed_sx = if flip_h { -sx } else { sx };
        let m11 = signed_sx * cos;
        let m12 = signed_sx * sin;
        let m21 = -sy * sin;
        let m22 = sy * cos;
        buf.extend_from_slice(&m11.to_be_bytes());
        buf.extend_from_slice(&m12.to_be_bytes());
        buf.extend_from_slice(&0.0f64.to_be_bytes());
        buf.extend_from_slice(&m21.to_be_bytes());
        buf.extend_from_slice(&m22.to_be_bytes());
        buf.extend_from_slice(&0.0f64.to_be_bytes());
    }

    #[derive(Debug, Clone)]
    pub struct FixtureImage {
        pub name: String,
        pub linked_path: String,
        pub payload: Option<Vec<u8>>,
        /// When set in PureRef 1.x or 2.x, reuses an earlier image's embedded asset ID.
        pub shared_asset_id: Option<i64>,
        pub x: f64,
        pub y: f64,
        pub width: u32,
        pub height: u32,
        pub sx: f64,
        pub sy: f64,
        pub rotation_deg: f64,
        pub flip_h: bool,
        pub z_index: f64,
        pub opacity: f64,
        pub grayscale: bool,
        pub non_rect_crop: bool,
        /// Optional group parent id (PureRef 2.x).
        pub parent_group: Option<i64>,
    }

    impl Default for FixtureImage {
        fn default() -> Self {
            Self {
                name: "ref".to_string(),
                linked_path: String::new(),
                payload: None,
                shared_asset_id: None,
                x: 0.0,
                y: 0.0,
                width: 200,
                height: 150,
                sx: 1.0,
                sy: 1.0,
                rotation_deg: 0.0,
                flip_h: false,
                z_index: 1.0,
                opacity: 1.0,
                grayscale: false,
                non_rect_crop: false,
                parent_group: None,
            }
        }
    }

    #[derive(Debug, Clone)]
    pub struct FixtureNote {
        pub text: String,
        pub x: f64,
        pub y: f64,
        pub width: f64,
        pub height: f64,
        pub z_index: f64,
        pub rotation_deg: f64,
        pub opacity: f64,
        pub parent_group: Option<i64>,
    }

    #[derive(Debug, Clone)]
    pub struct FixtureGroup {
        pub id: i64,
        pub name: String,
        pub dx: f64,
        pub dy: f64,
    }

    /// Builds a REAL PureRef 1.10 / 1.11.1 `.pur` binary file (224-byte header + PNG/duplicate/link
    /// image block + `GraphicsImageItem` & `GraphicsTextItem` records + trailing reference table).
    pub fn build_real_v1(
        viewport: Option<(i32, i32, f64)>,
        images: &[FixtureImage],
        notes: &[FixtureNote],
        unknown_items: usize,
    ) -> Vec<u8> {
        let mut out = vec![0u8; V1_HEADER_BYTES];
        // Version QString "1.10" (8 bytes UTF-16BE)
        out[0..4].copy_from_slice(&8u32.to_be_bytes());
        let ver_units: Vec<u16> = "1.10".encode_utf16().collect();
        for (i, u) in ver_units.iter().enumerate() {
            out[4 + i * 2..6 + i * 2].copy_from_slice(&u.to_be_bytes());
        }
        let total_items = (images.len() + notes.len() + unknown_items) as u16;
        let num_images = images.len() as u16;
        out[12..14].copy_from_slice(&total_items.to_be_bytes());
        out[14..16].copy_from_slice(&num_images.to_be_bytes());
        out[24..28].copy_from_slice(&12u32.to_be_bytes());
        out[40..44].copy_from_slice(&64u32.to_be_bytes());
        out[108..112].copy_from_slice(&u32::from(total_items).to_be_bytes());
        let (vx, vy, zoom) = viewport.unwrap_or((0, 0, 1.0));
        out[144..152].copy_from_slice(&zoom.to_be_bytes());
        out[176..184].copy_from_slice(&zoom.to_be_bytes());
        out[208..216].copy_from_slice(&1.0f64.to_be_bytes());
        out[216..220].copy_from_slice(&vx.to_be_bytes());
        out[220..224].copy_from_slice(&vy.to_be_bytes());

        // Write embedded images block, tracking `(start, end)` per image index.
        let mut img_addrs: Vec<(usize, usize)> = Vec::with_capacity(images.len());
        let mut first_id_for_shared: std::collections::HashMap<i64, u32> =
            std::collections::HashMap::new();
        for (idx, img) in images.iter().enumerate() {
            let item_id = (idx + 1) as u32;
            let start = out.len();
            if let Some(shared) = img.shared_asset_id {
                if let Some(&orig_id) = first_id_for_shared.get(&shared) {
                    out.extend_from_slice(&orig_id.to_be_bytes());
                } else {
                    first_id_for_shared.insert(shared, item_id);
                    if let Some(bytes) = &img.payload {
                        out.extend_from_slice(bytes);
                    } else {
                        out.extend_from_slice(&u32::MAX.to_be_bytes());
                    }
                }
            } else if let Some(bytes) = &img.payload {
                out.extend_from_slice(bytes);
            } else {
                out.extend_from_slice(&u32::MAX.to_be_bytes());
            }
            let end = out.len();
            img_addrs.push((start, end));
        }

        // Write GraphicsImageItem records
        for (idx, img) in images.iter().enumerate() {
            let item_id = (idx + 1) as u32;
            let rec_start = out.len();
            out.extend_from_slice(&0u64.to_be_bytes()); // placeholder end_address
            write_qstring(&mut out, "GraphicsImageItem");
            if img.linked_path.is_empty() {
                out.extend_from_slice(&u32::MAX.to_be_bytes());
            } else {
                write_qstring(&mut out, &img.linked_path);
            }
            if img.name.is_empty() {
                out.extend_from_slice(&u32::MAX.to_be_bytes());
            } else {
                write_qstring(&mut out, &img.name);
            }
            out.extend_from_slice(&1.0f64.to_be_bytes());
            write_v1_matrix(&mut out, img.sx, img.sy, img.rotation_deg, img.flip_h);
            out.extend_from_slice(&img.x.to_be_bytes());
            out.extend_from_slice(&img.y.to_be_bytes());
            out.extend_from_slice(&1.0f64.to_be_bytes());
            out.extend_from_slice(&item_id.to_be_bytes());
            out.extend_from_slice(&img.z_index.to_be_bytes());
            write_v1_matrix(&mut out, img.sx, img.sy, img.rotation_deg, img.flip_h);
            out.extend_from_slice(&0.0f64.to_be_bytes()); // cropX
            out.extend_from_slice(&0.0f64.to_be_bytes()); // cropY
            out.extend_from_slice(&1.0f64.to_be_bytes()); // cropScale
            let pt_count: u32 = if img.non_rect_crop { 7 } else { 0 };
            out.extend_from_slice(&pt_count.to_be_bytes());
            for _ in 0..pt_count {
                out.extend_from_slice(&[0u8; 4]);
                out.extend_from_slice(&0.0f64.to_be_bytes());
                out.extend_from_slice(&0.0f64.to_be_bytes());
            }
            out.extend_from_slice(&[0u8; 21]);
            out.extend_from_slice(&0u32.to_be_bytes()); // 0 children
            let rec_end = out.len() as u64;
            out[rec_start..rec_start + 8].copy_from_slice(&rec_end.to_be_bytes());
        }

        // Write GraphicsTextItem records
        for (idx, note) in notes.iter().enumerate() {
            let item_id = (images.len() + idx + 1) as u32;
            let rec_start = out.len();
            out.extend_from_slice(&0u64.to_be_bytes());
            write_qstring(&mut out, "GraphicsTextItem");
            write_qstring(&mut out, &note.text);
            write_v1_matrix(&mut out, 1.0, 1.0, note.rotation_deg, false);
            out.extend_from_slice(&note.x.to_be_bytes());
            out.extend_from_slice(&note.y.to_be_bytes());
            out.extend_from_slice(&1.0f64.to_be_bytes());
            out.extend_from_slice(&item_id.to_be_bytes());
            out.extend_from_slice(&note.z_index.to_be_bytes());
            // Foreground color
            out.push(1);
            let op_u16 = (note.opacity.clamp(0.0, 1.0) * f64::from(u16::MAX)) as u16;
            out.extend_from_slice(&op_u16.to_be_bytes());
            out.extend_from_slice(&[0xFF; 6]);
            out.extend_from_slice(&[0u8; 2]);
            // Background color
            out.push(1);
            out.extend_from_slice(&u16::MAX.to_be_bytes());
            out.extend_from_slice(&[0x20; 6]);
            out.extend_from_slice(&[0u8; 2]);
            out.extend_from_slice(&0u32.to_be_bytes()); // children
            let rec_end = out.len() as u64;
            out[rec_start..rec_start + 8].copy_from_slice(&rec_end.to_be_bytes());
        }

        // Optional unknown Graphics*Item records
        for _ in 0..unknown_items {
            let rec_start = out.len();
            out.extend_from_slice(&0u64.to_be_bytes());
            write_qstring(&mut out, "GraphicsCustomItem");
            out.extend_from_slice(&[0xAA; 16]);
            let rec_end = out.len() as u64;
            out[rec_start..rec_start + 8].copy_from_slice(&rec_end.to_be_bytes());
        }

        // Record `file_length` (offset where items end and trailing ref table begins).
        let file_length = out.len() as u64;
        out[16..24].copy_from_slice(&file_length.to_be_bytes());

        // Trailing folderLocation + 20-byte ref table
        write_qstring(&mut out, "");
        for (idx, &(start, end)) in img_addrs.iter().enumerate() {
            let item_id = (idx + 1) as u32;
            out.extend_from_slice(&item_id.to_be_bytes());
            out.extend_from_slice(&(start as u64).to_be_bytes());
            out.extend_from_slice(&(end as u64).to_be_bytes());
        }

        out
    }

    /// Builds a REAL PureRef 2.1 `.pur` file: an actual SQLite 3 database with PureRef 2.x tables
    /// (`items`, `items_images`, `images`, `items_notes`, `items_drawings`, `items_groups`,
    /// `scene`) whose first `H` bytes (`"SQLite format 3\0"...`) are relocated to the end of the
    /// file and replaced at offset 0 with the real PureRef 2.1 header (`QString "2.1"`, `u32`,
    /// `qint64 db_len` at offset 14, `QString "2.1.3"`, `QString` 64-byte hash, and JPEG preview).
    pub fn build_real_v2(
        bg_rgb: Option<(u8, u8, u8)>,
        groups: &[FixtureGroup],
        images: &[FixtureImage],
        notes: &[FixtureNote],
        drawings: usize,
        raw_sqlite_only: bool,
    ) -> Vec<u8> {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("build.sqlite");
        {
            let conn = Connection::open(&db_path).expect("create sqlite");
            conn.execute_batch(
                "CREATE TABLE scene (background_color TEXT);
                 CREATE TABLE items (
                     id INTEGER PRIMARY KEY,
                     parent INTEGER NOT NULL DEFAULT -1,
                     name TEXT,
                     transform TEXT,
                     sort_order INTEGER NOT NULL DEFAULT 0,
                     z REAL NOT NULL DEFAULT 0.0,
                     opacity REAL NOT NULL DEFAULT 1.0
                 );
                 CREATE TABLE images (
                     id INTEGER PRIMARY KEY,
                     data BLOB,
                     width INTEGER NOT NULL DEFAULT 0,
                     height INTEGER NOT NULL DEFAULT 0,
                     source TEXT,
                     origin TEXT
                 );
                 CREATE TABLE items_images (
                     id INTEGER PRIMARY KEY,
                     image INTEGER NOT NULL,
                     image_transform TEXT,
                     grayscale INTEGER NOT NULL DEFAULT 0,
                     crop_path TEXT
                 );
                 CREATE TABLE items_notes (
                     id INTEGER PRIMARY KEY,
                     text TEXT,
                     width REAL NOT NULL DEFAULT 240.0,
                     height REAL NOT NULL DEFAULT 160.0
                 );
                 CREATE TABLE items_drawings (
                     id INTEGER PRIMARY KEY,
                     strokes BLOB
                 );
                 CREATE TABLE items_groups (
                     id INTEGER PRIMARY KEY,
                     background_color TEXT
                 );",
            )
            .expect("schema");

            if let Some((r, g, b)) = bg_rgb {
                let qcolor = pack_qvariant_color(r, g, b);
                conn.execute("INSERT INTO scene (background_color) VALUES (?1)", [qcolor])
                    .expect("insert bg");
            }

            let mut next_item_id = 1i64;
            for grp in groups {
                next_item_id = next_item_id.max(grp.id + 1);
                let tr = pack_qvariant_transform(1.0, 1.0, 0.0, false, grp.dx, grp.dy);
                conn.execute(
                    "INSERT INTO items (id, parent, name, transform, sort_order, z, opacity)
                     VALUES (?1, -1, ?2, ?3, 0, 0.0, 1.0)",
                    params![grp.id, grp.name, tr],
                )
                .expect("insert group item");
                conn.execute(
                    "INSERT INTO items_groups (id, background_color) VALUES (?1, NULL)",
                    [grp.id],
                )
                .expect("insert group");
            }

            let mut inserted_assets: std::collections::HashSet<i64> =
                std::collections::HashSet::new();
            let mut next_asset_id = 1000i64;
            for (idx, img) in images.iter().enumerate() {
                let item_id = next_item_id;
                next_item_id += 1;

                let asset_id = match img.shared_asset_id {
                    Some(sid) => {
                        if inserted_assets.insert(sid) {
                            conn.execute(
                                "INSERT INTO images (id, data, width, height, source, origin)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                                params![
                                    sid,
                                    img.payload.as_deref(),
                                    i64::from(img.width),
                                    i64::from(img.height),
                                    if img.linked_path.is_empty() {
                                        None
                                    } else {
                                        Some(img.linked_path.as_str())
                                    },
                                    img.name.as_str(),
                                ],
                            )
                            .expect("insert shared image");
                        }
                        sid
                    }
                    None => {
                        let aid = next_asset_id;
                        next_asset_id += 1;
                        conn.execute(
                            "INSERT INTO images (id, data, width, height, source, origin)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                            params![
                                aid,
                                img.payload.as_deref(),
                                i64::from(img.width),
                                i64::from(img.height),
                                if img.linked_path.is_empty() {
                                    None
                                } else {
                                    Some(img.linked_path.as_str())
                                },
                                img.name.as_str(),
                            ],
                        )
                        .expect("insert image");
                        aid
                    }
                };

                let tr = pack_qvariant_transform(
                    img.sx,
                    img.sy,
                    img.rotation_deg,
                    img.flip_h,
                    img.x,
                    img.y,
                );
                let id_tr = pack_qvariant_transform(1.0, 1.0, 0.0, false, 0.0, 0.0);
                conn.execute(
                    "INSERT INTO items (id, parent, name, transform, sort_order, z, opacity)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        item_id,
                        img.parent_group.unwrap_or(-1),
                        img.name.as_str(),
                        tr,
                        idx as i64,
                        img.z_index,
                        img.opacity,
                    ],
                )
                .expect("insert img item");
                conn.execute(
                    "INSERT INTO items_images (id, image, image_transform, grayscale, crop_path)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        item_id,
                        asset_id,
                        id_tr,
                        i64::from(img.grayscale),
                        if img.non_rect_crop {
                            Some("polygon-mask")
                        } else {
                            None
                        },
                    ],
                )
                .expect("insert items_images");
            }

            for (idx, note) in notes.iter().enumerate() {
                let item_id = next_item_id;
                next_item_id += 1;
                let tr =
                    pack_qvariant_transform(1.0, 1.0, note.rotation_deg, false, note.x, note.y);
                conn.execute(
                    "INSERT INTO items (id, parent, name, transform, sort_order, z, opacity)
                     VALUES (?1, ?2, 'Note', ?3, ?4, ?5, ?6)",
                    params![
                        item_id,
                        note.parent_group.unwrap_or(-1),
                        tr,
                        (images.len() + idx) as i64,
                        note.z_index,
                        note.opacity,
                    ],
                )
                .expect("insert note item");
                conn.execute(
                    "INSERT INTO items_notes (id, text, width, height) VALUES (?1, ?2, ?3, ?4)",
                    params![item_id, note.text.as_str(), note.width, note.height],
                )
                .expect("insert items_notes");
            }

            for idx in 0..drawings {
                let item_id = next_item_id;
                next_item_id += 1;
                let tr = pack_qvariant_transform(1.0, 1.0, 0.0, false, 0.0, 0.0);
                conn.execute(
                    "INSERT INTO items (id, parent, name, transform, sort_order, z, opacity)
                     VALUES (?1, -1, 'Drawing', ?2, ?3, 0.0, 1.0)",
                    params![item_id, tr, (images.len() + notes.len() + idx) as i64],
                )
                .expect("insert drawing item");
                conn.execute(
                    "INSERT INTO items_drawings (id, strokes) VALUES (?1, ?2)",
                    params![item_id, b"freehand-stroke".as_slice()],
                )
                .expect("insert items_drawings");
            }
        }

        let db_bytes = std::fs::read(&db_path).expect("read sqlite bytes");
        if raw_sqlite_only {
            return db_bytes;
        }

        // Build real PureRef 2.1 header (`QString "2.1"` | `u32` | `qint64 db_len` at offset 14 |
        // `QString "2.1.3"` | `QString` 32-char hex hash (64 bytes UTF-16BE) | `u32 thumb_len + thumb`)
        let mut header = Vec::new();
        write_qstring(&mut header, "2.1"); // 4 + 6 = 10 bytes
        header.extend_from_slice(&0u32.to_be_bytes()); // offset 10..14
        header.extend_from_slice(&(db_bytes.len() as i64).to_be_bytes()); // offset 14..22
        write_qstring(&mut header, "2.1.3");
        write_qstring(&mut header, "0123456789abcdef0123456789abcdef"); // 64 bytes UTF-16BE
        let fake_thumb = [0xFFu8, 0xD8, 0xFF, 0xD9];
        header.extend_from_slice(&(fake_thumb.len() as u32).to_be_bytes());
        header.extend_from_slice(&fake_thumb);

        let h = header.len();
        assert!(
            h < db_bytes.len(),
            "SQLite DB must be larger than PureRef header"
        );

        // file = header + db[H..] + db[..H]
        let mut out = Vec::with_capacity(db_bytes.len() + h);
        out.extend_from_slice(&header);
        out.extend_from_slice(&db_bytes[h..]);
        out.extend_from_slice(&db_bytes[..h]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{
        FixtureGroup, FixtureImage, FixtureNote, build_real_v1, build_real_v2, qcompress,
    };
    use super::*;

    fn tiny_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode png");
        out
    }

    fn tiny_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        out
    }

    fn tiny_webp() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([20, 120, 220, 255]));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::WebP)
            .expect("encode webp");
        out
    }

    fn tiny_bmp() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([100, 150, 200]));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Bmp)
            .expect("encode bmp");
        out
    }

    #[test]
    fn pureref_path_extension_and_strict_bmp_magic_detection() {
        assert!(is_pureref_path(Path::new("board.pur")));
        assert!(is_pureref_path(Path::new("/tmp/Character Refs.PUR")));
        assert!(!is_pureref_path(Path::new("board.pure")));
        assert!(!is_pureref_path(Path::new("board.eaglepack")));

        // Strict BMP sniffing: real BMP passes; arbitrary "BM..." text or short payload rejected!
        let bmp = tiny_bmp();
        assert_eq!(detect_image_ext(&bmp), Some("bmp"));
        assert_eq!(detect_image_ext(b"BM"), None);
        assert_eq!(detect_image_ext(b"BM_NOT_A_BITMAP_AT_ALL_0123456789"), None);
    }

    #[test]
    fn decompose_qtransform_handles_rotation_flip_and_scale() {
        let id = decompose_qtransform(1.0, 0.0, 0.0, 1.0, 10.0, -20.0);
        assert!(!id.flip_h);
        assert!((id.sx - 1.0).abs() < 1e-6);
        assert!((id.sy - 1.0).abs() < 1e-6);
        assert!(id.rotation_deg.abs() < 1e-6);
        assert_eq!((id.tx, id.ty), (10.0, -20.0));

        let rad = 45.0_f64.to_radians();
        let m11 = -2.0 * rad.cos();
        let m12 = -2.0 * rad.sin();
        let m21 = -1.5 * rad.sin();
        let m22 = 1.5 * rad.cos();
        let d = decompose_qtransform(m11, m12, m21, m22, 0.0, 0.0);
        assert!(d.flip_h);
        assert!((d.sx - 2.0).abs() < 1e-6);
        assert!((d.sy - 1.5).abs() < 1e-6);
        assert!((d.rotation_deg - 45.0).abs() < 1e-4);

        let bad = decompose_qtransform(f64::NAN, 0.0, 0.0, f64::INFINITY, 0.0, 0.0);
        assert_eq!((bad.sx, bad.sy, bad.rotation_deg), (1.0, 1.0, 0.0));
    }

    #[test]
    fn parses_real_pureref_v1_binary_scene_with_duplicates_crops_notes_and_cleanup() {
        let png = tiny_png(16, 12, [200, 40, 60, 255]);
        let jpg = tiny_jpeg(20, 10, [40, 160, 80]);

        let bytes = build_real_v1(
            Some((-120, 45, 1.25)),
            &[
                FixtureImage {
                    name: "hero_pose".into(),
                    payload: Some(png),
                    shared_asset_id: Some(1),
                    x: 100.0,
                    y: -50.0,
                    sx: 2.0,
                    sy: 2.0,
                    rotation_deg: 30.0,
                    flip_h: true,
                    z_index: 5.0,
                    non_rect_crop: true,
                    ..Default::default()
                },
                FixtureImage {
                    name: "hero_pose_dup".into(),
                    shared_asset_id: Some(1), // 4-byte duplicate marker referencing item 1!
                    x: 340.0,
                    y: -50.0,
                    sx: 1.5,
                    sy: 1.5,
                    z_index: 6.0,
                    ..Default::default()
                },
                FixtureImage {
                    name: "lighting_jpg".into(),
                    payload: Some(jpg),
                    x: 420.0,
                    y: 80.0,
                    sx: 3.0,
                    sy: 3.0,
                    z_index: 2.0,
                    ..Default::default()
                },
            ],
            &[FixtureNote {
                text: "<p>Rim light &amp; warm bounce</p><p>Keep shadow\x07 crisp</p>".into(),
                x: -80.0,
                y: 220.0,
                width: 240.0,
                height: 160.0,
                z_index: 10.0,
                rotation_deg: 0.0,
                opacity: 0.9,
                parent_group: None,
            }],
            1, // 1 unknown GraphicsCustomItem skipped zero-copy
        );

        let dir = tempfile::tempdir().unwrap();
        let pur_path = dir.path().join("v1_study.pur");
        std::fs::write(&pur_path, &bytes).unwrap();

        let extracted = extract_pureref(&pur_path).expect("parse real v1 .pur");
        assert_eq!(
            extracted.version,
            PurerefVersion::V1 {
                minor: 10,
                patch: 0
            }
        );
        assert_eq!(extracted.viewport, Some((-120.0, 45.0, 1.25)));
        assert_eq!(extracted.images.len(), 3);
        assert_eq!(extracted.notes.len(), 1);
        assert_eq!(extracted.skipped.non_rectangular_crops, 1);
        assert_eq!(extracted.skipped.unknown_elements, 1);

        // Ordered by z: lighting_jpg (z=2), hero_pose (z=5), hero_pose_dup (z=6)
        assert_eq!(extracted.images[0].name, "lighting_jpg");
        assert_eq!(
            extracted.images[0]
                .source
                .path()
                .extension()
                .and_then(|e| e.to_str()),
            Some("jpg")
        );
        let hero = &extracted.images[1];
        let dup = &extracted.images[2];
        assert_eq!(hero.name, "hero_pose");
        assert!(hero.flip_h);
        assert!(hero.has_non_rectangular_crop);
        assert!((hero.rotation_deg - 30.0).abs() < 1e-2);
        assert!((hero.width - 32.0).abs() < 1e-2); // 16 * 2.0
        assert!((hero.height - 24.0).abs() < 1e-2); // 12 * 2.0
        // Duplicate image reuses the exact same extracted PNG file!
        assert_eq!(hero.source, dup.source);

        assert_eq!(
            extracted.notes[0].text,
            "Rim light & warm bounce\nKeep shadow crisp"
        );

        let tmp_parent = hero.source.path().parent().unwrap().to_path_buf();
        assert!(tmp_parent.exists());
        drop(extracted);
        assert!(!tmp_parent.exists());
    }

    #[test]
    fn parses_real_pureref_v2_relocated_and_raw_sqlite_with_groups_assets_and_linked() {
        let dir = tempfile::tempdir().unwrap();
        let linked_ok = dir.path().join("linked_local.png");
        std::fs::write(&linked_ok, tiny_png(8, 8, [10, 200, 150, 255])).unwrap();
        let missing_path = dir.path().join("does_not_exist.png");

        let png = tiny_png(12, 12, [90, 30, 210, 255]);
        let webp = tiny_webp();

        let groups = vec![FixtureGroup {
            id: 500,
            name: "Character Group".into(),
            dx: 100.0,
            dy: 50.0,
        }];
        let images = vec![
            FixtureImage {
                name: "pose_left".into(),
                payload: Some(png.clone()),
                shared_asset_id: Some(7),
                x: 20.0,
                y: 30.0,
                width: 240,
                height: 240,
                z_index: 1.0,
                parent_group: Some(500), // world pos = (120, 80)
                ..Default::default()
            },
            FixtureImage {
                name: "pose_mirrored".into(),
                shared_asset_id: Some(7),
                x: 280.0,
                y: 0.0,
                width: 240,
                height: 240,
                flip_h: true,
                grayscale: true,
                z_index: 2.0,
                opacity: 0.01, // clamped up to MIN_PUREREF_OPACITY
                non_rect_crop: true,
                ..Default::default()
            },
            FixtureImage {
                name: "webp_qcomp".into(),
                payload: Some(qcompress(&webp)), // qCompress-wrapped WebP BLOB
                x: 0.0,
                y: 300.0,
                width: 160,
                height: 120,
                rotation_deg: 90.0,
                z_index: 3.0,
                ..Default::default()
            },
            FixtureImage {
                name: "linked_ok".into(),
                linked_path: linked_ok.to_string_lossy().into_owned(),
                x: 200.0,
                y: 300.0,
                width: 128,
                height: 128,
                z_index: 4.0,
                ..Default::default()
            },
            FixtureImage {
                name: "missing_ref".into(),
                linked_path: missing_path.to_string_lossy().into_owned(),
                z_index: 5.0,
                ..Default::default()
            },
        ];
        let notes = vec![FixtureNote {
            text: "Color palette key".into(),
            x: 560.0,
            y: 20.0,
            width: 220.0,
            height: 120.0,
            z_index: 9.0,
            rotation_deg: 0.0,
            opacity: 1.0,
            parent_group: Some(500), // world pos = (660, 70)
        }];

        // 1. Wrapped PureRef 2.1 relocated-header SQLite `.pur`
        let bytes = build_real_v2(Some((0x2B, 0x2D, 0x31)), &groups, &images, &notes, 2, false);
        assert_ne!(&bytes[..16], SQLITE_MAGIC, "header must be relocated");
        let pur_path = dir.path().join("v2_board.pur");
        std::fs::write(&pur_path, &bytes).unwrap();

        let extracted = extract_pureref(&pur_path).expect("parse real v2 .pur");
        assert_eq!(extracted.version, PurerefVersion::V2 { minor: 1, patch: 0 });
        assert_eq!(extracted.background_hex.as_deref(), Some("#2B2D31"));
        assert_eq!(extracted.images.len(), 4);
        assert_eq!(extracted.notes.len(), 1);
        assert_eq!(extracted.skipped.missing_linked, 1);
        assert_eq!(extracted.skipped.unsupported_drawings, 2);
        assert_eq!(extracted.skipped.non_rectangular_crops, 1);

        // Group transform applied to child image & note!
        assert!((extracted.images[0].x - 120.0).abs() < 1e-3);
        assert!((extracted.images[0].y - 80.0).abs() < 1e-3);
        assert!((extracted.notes[0].x - 660.0).abs() < 1e-3);
        assert!((extracted.notes[0].y - 70.0).abs() < 1e-3);

        // Shared asset placements point to the exact same extracted file.
        assert_eq!(extracted.images[0].source, extracted.images[1].source);
        assert!(extracted.images[1].flip_h);
        assert!(extracted.images[1].grayscale);
        assert!((extracted.images[1].opacity - MIN_PUREREF_OPACITY).abs() < 1e-5);
        assert_eq!(
            extracted.images[2]
                .source
                .path()
                .extension()
                .and_then(|e| e.to_str()),
            Some("webp")
        );
        assert!(matches!(
            extracted.images[3].source,
            PurerefImageSource::Linked(_)
        ));

        // 2. Raw un-relocated SQLite 3 PureRef 2.x `.pur` also parses cleanly.
        let raw_db_bytes = build_real_v2(Some((0x10, 0x20, 0x30)), &[], &images[..1], &[], 0, true);
        assert_eq!(&raw_db_bytes[..16], SQLITE_MAGIC);
        let raw_path = dir.path().join("v2_raw.pur");
        std::fs::write(&raw_path, &raw_db_bytes).unwrap();
        let raw_extracted = extract_pureref(&raw_path).expect("parse raw sqlite v2 .pur");
        assert_eq!(raw_extracted.background_hex.as_deref(), Some("#102030"));
        assert_eq!(raw_extracted.images.len(), 1);
    }

    #[test]
    fn linked_path_security_rejects_out_of_root_ancestor_symlinks_traversal_and_non_image_exts() {
        let board_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();

        let inside_png = board_dir.path().join("ok.png");
        let outside_png = outside_dir.path().join("secret.png");
        let fake_pur = board_dir.path().join("evil.pur");
        let fake_pack = board_dir.path().join("evil.eaglepack");
        let fake_txt = board_dir.path().join("notes.txt");
        let subdir = board_dir.path().join("sub");
        std::fs::create_dir(&subdir).unwrap();
        let nested_png = subdir.join("nested.png");

        let png_bytes = tiny_png(4, 4, [1, 2, 3, 255]);
        std::fs::write(&inside_png, &png_bytes).unwrap();
        std::fs::write(&outside_png, &png_bytes).unwrap();
        std::fs::write(&fake_pur, &png_bytes).unwrap(); // PNG magic with .pur extension!
        std::fs::write(&fake_pack, &png_bytes).unwrap(); // PNG magic with .eaglepack extension!
        std::fs::write(&fake_txt, &png_bytes).unwrap(); // PNG magic with .txt extension!
        std::fs::write(&nested_png, &png_bytes).unwrap();

        #[allow(unused_mut)]
        let mut images = vec![
            // Valid file inside board_dir -> accepted
            FixtureImage {
                name: "ok".into(),
                linked_path: inside_png.to_string_lossy().into_owned(),
                ..Default::default()
            },
            // Out-of-root regular file -> REJECTED (prevents arbitrary local file exfiltration!)
            FixtureImage {
                name: "outside".into(),
                linked_path: outside_png.to_string_lossy().into_owned(),
                ..Default::default()
            },
            // Relative traversal `..` -> REJECTED
            FixtureImage {
                name: "traversal".into(),
                linked_path: format!("{}/../ok.png", subdir.display()),
                ..Default::default()
            },
            // NUL byte -> REJECTED
            FixtureImage {
                name: "nul".into(),
                linked_path: format!("{}\0.png", inside_png.display()),
                ..Default::default()
            },
            // Directory -> REJECTED
            FixtureImage {
                name: "dir".into(),
                linked_path: subdir.to_string_lossy().into_owned(),
                ..Default::default()
            },
            // Non-image extensions with PNG magic (`evil.pur`, `evil.eaglepack`, `notes.txt`) -> REJECTED
            FixtureImage {
                name: "evil_pur".into(),
                linked_path: fake_pur.to_string_lossy().into_owned(),
                ..Default::default()
            },
            FixtureImage {
                name: "evil_pack".into(),
                linked_path: fake_pack.to_string_lossy().into_owned(),
                ..Default::default()
            },
            FixtureImage {
                name: "fake_txt".into(),
                linked_path: fake_txt.to_string_lossy().into_owned(),
                ..Default::default()
            },
        ];

        #[cfg(unix)]
        {
            // Leaf symlink -> REJECTED
            let leaf_link = board_dir.path().join("leaf_link.png");
            std::os::unix::fs::symlink(&inside_png, &leaf_link).unwrap();
            images.push(FixtureImage {
                name: "leaf_symlink".into(),
                linked_path: leaf_link.to_string_lossy().into_owned(),
                ..Default::default()
            });

            // Ancestor directory symlink pointing OUTSIDE board_dir -> REJECTED
            let outside_dir_link = board_dir.path().join("dir_escape");
            std::os::unix::fs::symlink(outside_dir.path(), &outside_dir_link).unwrap();
            images.push(FixtureImage {
                name: "ancestor_symlink_outside".into(),
                linked_path: outside_dir_link
                    .join("secret.png")
                    .to_string_lossy()
                    .into_owned(),
                ..Default::default()
            });

            // Ancestor directory symlink pointing INSIDE board_dir -> REJECTED
            let inside_dir_link = board_dir.path().join("dir_alias");
            std::os::unix::fs::symlink(&subdir, &inside_dir_link).unwrap();
            images.push(FixtureImage {
                name: "ancestor_symlink_inside".into(),
                linked_path: inside_dir_link
                    .join("nested.png")
                    .to_string_lossy()
                    .into_owned(),
                ..Default::default()
            });
        }

        let bytes = build_real_v2(None, &[], &images, &[], 0, false);
        let pur_path = board_dir.path().join("security.pur");
        std::fs::write(&pur_path, &bytes).unwrap();

        let extracted = extract_pureref(&pur_path).expect("graceful skip");
        assert_eq!(extracted.images.len(), 1, "only ok.png should be accepted");
        assert_eq!(extracted.images[0].name, "ok");
        let expected_unsafe = if cfg!(unix) { 10 } else { 7 };
        assert_eq!(extracted.skipped.unsafe_linked, expected_unsafe);
    }

    #[test]
    fn quncompress_bounded_blocks_declared_actual_and_zero_padded_zip_bombs() {
        // 1. Declared size bomb rejected before allocating.
        let mut declared = Vec::new();
        declared.extend_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
        declared.extend_from_slice(&[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        assert!(quncompress_bounded(&declared, 64 * 1024, 100).is_err());

        // 2. Actual bomb with lying small declared size rejected via Read::take.
        let two_mib = vec![0u8; 2 * 1024 * 1024];
        let mut lying = qcompress(&two_mib);
        lying[..4].copy_from_slice(&100u32.to_be_bytes());
        assert!(quncompress_bounded(&lying, 128 * 1024, 100).is_err());

        // 3. Trailing-zero-padded zip bomb: compressed stream is ~2 KiB -> inflates to 2 MiB
        //    (> 500x ratio!), padded with 100 KiB of trailing zero bytes so
        //    `compressed.len() * 100 > 2 MiB`, yet `total_in()` catches it!
        let mut padded_bomb = qcompress(&two_mib);
        padded_bomb.extend_from_slice(&vec![0u8; 100 * 1024]);
        let err = quncompress_bounded(&padded_bomb, 8 * 1024 * 1024, 100)
            .expect_err("zero-padded zip bomb must be rejected by total_in() ratio guard");
        assert!(
            err.to_string().contains("decompression ratio"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn adversarial_inputs_truncation_limits_and_zero_leftover_tempdirs() {
        // Bad / empty / synthetic-invented headers rejected cleanly.
        assert!(parse_pureref_bytes(b"", PurerefLimits::default()).is_err());
        assert!(parse_pureref_bytes(b"NOTAPURFILE1234567890", PurerefLimits::default()).is_err());
        assert!(
            parse_pureref_bytes(
                b"PUR\0\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
                PurerefLimits::default()
            )
            .is_err(),
            "old invented PUR\\0 format must not be accepted"
        );

        // Non-PureRef SQLite DB rejected cleanly.
        let non_pur_dir = tempfile::tempdir().unwrap();
        let non_pur_db = non_pur_dir.path().join("other.sqlite");
        {
            let conn = Connection::open(&non_pur_db).unwrap();
            conn.execute("CREATE TABLE foo (id INTEGER)", []).unwrap();
        }
        let non_pur_bytes = std::fs::read(&non_pur_db).unwrap();
        assert!(parse_pureref_bytes(&non_pur_bytes, PurerefLimits::default()).is_err());

        // Oversized single image & total extracted bytes caps.
        let png = tiny_png(32, 32, [40, 80, 120, 255]);
        let v2_two = build_real_v2(
            None,
            &[],
            &[
                FixtureImage {
                    name: "one".into(),
                    payload: Some(png.clone()),
                    ..Default::default()
                },
                FixtureImage {
                    name: "two".into(),
                    payload: Some(png.clone()),
                    ..Default::default()
                },
            ],
            &[],
            0,
            false,
        );

        let temp_probe = tempfile::tempdir().unwrap();
        let count_leftovers = || std::fs::read_dir(temp_probe.path()).unwrap().count();

        let single_cap = PurerefLimits {
            max_single_image_bytes: (png.len() / 2) as u64,
            ..PurerefLimits::default()
        };
        assert!(
            parse_pureref_bytes_in(&v2_two, single_cap, None, Some(temp_probe.path())).is_err()
        );
        assert_eq!(count_leftovers(), 0);

        let total_cap = PurerefLimits {
            max_total_extracted_bytes: (png.len() + png.len() / 2) as u64,
            ..PurerefLimits::default()
        };
        let err = parse_pureref_bytes_in(&v2_two, total_cap, None, Some(temp_probe.path()))
            .expect_err("total extracted cap must fail");
        assert!(
            err.to_string()
                .contains("total extracted images exceed limit")
        );
        assert_eq!(count_leftovers(), 0);

        // Truncation cap (`max_items`) keeps first N items and records `truncated_over_limit`.
        let many: Vec<FixtureImage> = (0..10)
            .map(|i| FixtureImage {
                name: format!("img_{i}"),
                payload: Some(png.clone()),
                x: (i as f64) * 50.0,
                z_index: i as f64,
                ..Default::default()
            })
            .collect();
        let v2_many = build_real_v2(None, &[], &many, &[], 0, false);
        let max_5 = PurerefLimits {
            max_items: 5,
            ..PurerefLimits::default()
        };
        let trunc = parse_pureref_bytes(&v2_many, max_5).expect("truncate over max_items");
        assert_eq!(trunc.images.len(), 5);
        assert_eq!(trunc.skipped.truncated_over_limit, 5);

        // Hard raw-record cap rejects adversarial scenes claiming > max_raw_records.
        let tiny_raw = PurerefLimits {
            max_raw_records: 3,
            ..PurerefLimits::default()
        };
        assert!(parse_pureref_bytes(&v2_many, tiny_raw).is_err());

        // Fuzz-style truncation across every byte boundary of real v1 and sample cuts of v2.
        let v1_scene = build_real_v1(
            None,
            &[FixtureImage {
                name: "fuzz".into(),
                payload: Some(png),
                ..Default::default()
            }],
            &[FixtureNote {
                text: "Note".into(),
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 80.0,
                z_index: 1.0,
                rotation_deg: 0.0,
                opacity: 1.0,
                parent_group: None,
            }],
            0,
        );
        for cut in 0..v1_scene.len() {
            let _ = parse_pureref_bytes_in(
                &v1_scene[..cut],
                PurerefLimits::default(),
                None,
                Some(temp_probe.path()),
            );
        }
        for cut in [0, 8, 16, 22, 64, 128, v2_two.len() / 2, v2_two.len() - 1] {
            let _ = parse_pureref_bytes_in(
                &v2_two[..cut],
                PurerefLimits::default(),
                None,
                Some(temp_probe.path()),
            );
        }
        assert_eq!(count_leftovers(), 0);

        // Symlinked `.pur` source path is refused cleanly.
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("real.pur");
            std::fs::write(&real, &v2_two).unwrap();
            let link = dir.path().join("link.pur");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(extract_pureref(&link).is_err());
        }
    }
}
