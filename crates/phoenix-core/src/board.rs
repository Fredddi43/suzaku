//! PureRef-style Reference Moodboard / Canvas data model and atomic JSON persistence.
//!
//! Moodboards live as a single portable JSON file at `<data_dir>/boards.json`, written with
//! [`crate::atomic_fs`] (temp sibling + fsync + atomic rename + parent directory sync). Storing
//! boards outside SQLite keeps persistence conflict-free and trivial to inspect, back up, or sync.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::atomic_fs::{self, WriteOptions};
use crate::error::{PhoenixError, Result};
use crate::image_edit::{CROP_UNIT, CropRect};

/// File name inside `<data_dir>` storing all moodboards.
pub const BOARDS_FILENAME: &str = "boards.json";
/// Sibling cross-process advisory lock file serializing `boards.json` read-modify-write cycles.
pub const BOARDS_LOCK_FILENAME: &str = ".boards.json.lock";
/// Current JSON schema version written to `boards.json`.
pub const BOARDS_SCHEMA_VERSION: u32 = 1;
/// Maximum number of moodboards persisted in one library.
pub const MAX_BOARDS: usize = 200;
/// Maximum number of items placed on a single moodboard.
pub const MAX_ITEMS_PER_BOARD: usize = 500;
/// Maximum Unicode scalar values allowed in a moodboard name.
pub const MAX_BOARD_NAME_CHARS: usize = 120;
/// Maximum Unicode scalar values allowed in a board item's note.
pub const MAX_BOARD_NOTE_CHARS: usize = 2_000;
/// Maximum byte length allowed for board or board-item IDs.
pub const MAX_BOARD_ID_LEN: usize = 80;
/// Maximum `boards.json` size accepted on load (16 MiB).
pub const MAX_BOARD_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Minimum allowed canvas viewport zoom factor.
pub const MIN_VIEWPORT_ZOOM: f32 = 0.05;
/// Maximum allowed canvas viewport zoom factor.
pub const MAX_VIEWPORT_ZOOM: f32 = 16.0;
/// Minimum width or height (in world units) of a placed board item.
pub const MIN_ITEM_EXTENT: f32 = 16.0;
/// Maximum width or height (in world units) of a placed board item.
pub const MAX_ITEM_EXTENT: f32 = 100_000.0;
/// Maximum absolute value for world/viewport coordinates.
pub const MAX_COORD_ABS: f32 = 1_000_000.0;
/// Sentinel `BoardItem::item_id` for standalone sticky notes placed on a moodboard canvas.
///
/// Matches `BOARD_NOTE_ITEM_ID` in Suzaku Mobile (`mobile/src/ui/boards.ts`), passes
/// [`is_valid_item_ref`], never collides with a library item ID, and round-trips cleanly in
/// `boards.json` schema v1.
pub const BOARD_NOTE_ITEM_ID: &str = "board-note";
/// Default world width for newly created standalone sticky notes (matches Suzaku Mobile).
pub const DEFAULT_NOTE_WIDTH: f32 = 240.0;
/// Default world height for newly created standalone sticky notes (matches Suzaku Mobile).
pub const DEFAULT_NOTE_HEIGHT: f32 = 160.0;
/// Minimum card opacity exposed in desktop UI controls so cards remain visible and clickable.
pub const MIN_UI_OPACITY: f32 = 0.10;

fn default_viewport_zoom() -> f32 {
    1.0
}

fn default_opacity() -> f32 {
    1.0
}

fn default_schema_version() -> u32 {
    BOARDS_SCHEMA_VERSION
}

/// One library reference placed on a [`Moodboard`] canvas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoardItem {
    /// Unique identifier of this placement within the board.
    pub id: String,
    /// Library item external identifier (`eagle_id`, or stringified numeric id when absent).
    pub item_id: String,
    /// World X coordinate of the item's top-left corner.
    pub x: f32,
    /// World Y coordinate of the item's top-left corner.
    pub y: f32,
    /// Width of the item in world units.
    pub width: f32,
    /// Height of the item in world units.
    pub height: f32,
    /// Stacking order (higher values render on top).
    #[serde(default)]
    pub z_index: i32,
    /// Mirror the image horizontally on the board (non-destructive).
    #[serde(default)]
    pub flip_h: bool,
    /// Display in Rec.709 luminance grayscale on the board (non-destructive).
    #[serde(default)]
    pub grayscale: bool,
    /// Clockwise rotation in degrees (0/90/180/270 or free angle).
    #[serde(default)]
    pub rotation_deg: f32,
    /// Opacity multiplier in `0.0..=1.0`.
    #[serde(default = "default_opacity")]
    pub opacity: f32,
    /// Optional caption or reference note attached to this placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Optional non-destructive crop rectangle in `1 / CROP_UNIT` source-image coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<CropRect>,
}

/// A PureRef-style infinite-canvas moodboard of library references.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Moodboard {
    /// Stable unique board identifier (ASCII alphanumeric, `-`, `_`).
    pub id: String,
    /// Display name shown in the sidebar and toolbar.
    pub name: String,
    /// Creation timestamp (UTC milliseconds since epoch).
    #[serde(default)]
    pub created_at_ms: i64,
    /// Last modification timestamp (UTC milliseconds since epoch).
    #[serde(default)]
    pub updated_at_ms: i64,
    /// World X coordinate at the top-left of the viewport.
    #[serde(default)]
    pub viewport_x: f32,
    /// World Y coordinate at the top-left of the viewport.
    #[serde(default)]
    pub viewport_y: f32,
    /// Canvas zoom factor (`1.0` = 100%).
    #[serde(default = "default_viewport_zoom")]
    pub viewport_zoom: f32,
    /// Optional custom canvas background color (`#RRGGBB` or `#RRGGBBAA`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_hex: Option<String>,
    /// Items placed on this moodboard.
    #[serde(default)]
    pub items: Vec<BoardItem>,
}

/// Versioned envelope persisted to `<data_dir>/boards.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MoodboardStore {
    #[serde(default = "default_schema_version")]
    pub version: u32,
    #[serde(default)]
    pub boards: Vec<Moodboard>,
}

impl Default for MoodboardStore {
    fn default() -> Self {
        Self {
            version: BOARDS_SCHEMA_VERSION,
            boards: Vec::new(),
        }
    }
}

/// Returns `true` when `id` is a safe, portable board or board-item identifier.
pub fn is_valid_board_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_BOARD_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Returns `true` when `item_id` is a safe library item reference string.
pub fn is_valid_item_ref(item_id: &str) -> bool {
    let trimmed = item_id.trim();
    !trimmed.is_empty()
        && trimmed.len() <= MAX_BOARD_ID_LEN
        && trimmed == item_id
        && !trimmed.chars().any(char::is_control)
}

/// Returns `true` when `hex` is a valid `#RRGGBB` or `#RRGGBBAA` color string.
pub fn is_valid_hex_color(hex: &str) -> bool {
    let Some(rest) = hex.strip_prefix('#') else {
        return false;
    };
    (rest.len() == 6 || rest.len() == 8) && rest.bytes().all(|b| b.is_ascii_hexdigit())
}

fn check_finite_coord(value: f32, field: &str) -> Result<()> {
    if !value.is_finite() || value.abs() > MAX_COORD_ABS {
        return Err(PhoenixError::InvalidInput(format!(
            "{field} must be a finite number within ±{MAX_COORD_ABS}"
        )));
    }
    Ok(())
}

/// Sanitizes a board note or caption to match [`BoardItem::validate`] and Suzaku Mobile's
/// `sanitizeBoardNote`: normalizes line endings to `\n`, strips disallowed control characters
/// (keeping `\n` and `\t`), truncates to [`MAX_BOARD_NOTE_CHARS`] Unicode scalar values, and
/// returns `None` when the remaining text is blank.
pub fn sanitize_board_note(raw: &str) -> Option<String> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let cleaned: String = normalized
        .chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .take(MAX_BOARD_NOTE_CHARS)
        .collect();
    if cleaned.trim().is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

impl BoardItem {
    /// Returns `true` when this placement is a standalone sticky note rather than a library item.
    #[inline]
    pub fn is_sticky_note(&self) -> bool {
        self.item_id == BOARD_NOTE_ITEM_ID
    }

    /// Validates geometry, floats, identifiers, and text limits for one placed item.
    pub fn validate(&self) -> Result<()> {
        if !is_valid_board_id(&self.id) {
            return Err(PhoenixError::InvalidInput(format!(
                "invalid board item id `{}`",
                self.id
            )));
        }
        if !is_valid_item_ref(&self.item_id) {
            return Err(PhoenixError::InvalidInput(format!(
                "invalid library item_id `{}`",
                self.item_id
            )));
        }
        check_finite_coord(self.x, "item.x")?;
        check_finite_coord(self.y, "item.y")?;
        if !self.width.is_finite() || !(MIN_ITEM_EXTENT..=MAX_ITEM_EXTENT).contains(&self.width) {
            return Err(PhoenixError::InvalidInput(format!(
                "item.width must be finite and in {MIN_ITEM_EXTENT}..={MAX_ITEM_EXTENT}"
            )));
        }
        if !self.height.is_finite() || !(MIN_ITEM_EXTENT..=MAX_ITEM_EXTENT).contains(&self.height) {
            return Err(PhoenixError::InvalidInput(format!(
                "item.height must be finite and in {MIN_ITEM_EXTENT}..={MAX_ITEM_EXTENT}"
            )));
        }
        if !self.rotation_deg.is_finite() || self.rotation_deg.abs() > 360_000.0 {
            return Err(PhoenixError::InvalidInput(
                "item.rotation_deg must be a finite angle".to_string(),
            ));
        }
        if !self.opacity.is_finite() || !(0.0..=1.0).contains(&self.opacity) {
            return Err(PhoenixError::InvalidInput(
                "item.opacity must be finite and in 0.0..=1.0".to_string(),
            ));
        }
        if let Some(note) = &self.note {
            if note.chars().count() > MAX_BOARD_NOTE_CHARS {
                return Err(PhoenixError::InvalidInput(format!(
                    "item.note must be at most {MAX_BOARD_NOTE_CHARS} characters"
                )));
            }
            if note
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t')
            {
                return Err(PhoenixError::InvalidInput(
                    "item.note must not contain control characters".to_string(),
                ));
            }
        }
        if let Some(crop) = self.crop {
            if self.is_sticky_note() {
                return Err(PhoenixError::InvalidInput(
                    "sticky notes cannot have a crop rectangle".to_string(),
                ));
            }
            if !crop.is_valid() {
                return Err(PhoenixError::InvalidInput(format!(
                    "item.crop must have positive width/height within 0..={CROP_UNIT}"
                )));
            }
        }
        Ok(())
    }
}

impl Moodboard {
    /// Creates an empty moodboard with default viewport `(0, 0, 1.0)`.
    pub fn new(id: impl Into<String>, name: impl Into<String>, now_ms: i64) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            viewport_x: 0.0,
            viewport_y: 0.0,
            viewport_zoom: 1.0,
            background_hex: None,
            items: Vec::new(),
        }
    }

    /// Validates this moodboard and all of its items.
    pub fn validate(&self) -> Result<()> {
        if !is_valid_board_id(&self.id) {
            return Err(PhoenixError::InvalidInput(format!(
                "invalid board id `{}`",
                self.id
            )));
        }
        let name = self.name.trim();
        if name.is_empty() {
            return Err(PhoenixError::InvalidInput(
                "board name must not be empty".to_string(),
            ));
        }
        if name != self.name {
            return Err(PhoenixError::InvalidInput(
                "board name must not have leading or trailing whitespace".to_string(),
            ));
        }
        if name.chars().any(char::is_control) {
            return Err(PhoenixError::InvalidInput(
                "board name must not contain control characters".to_string(),
            ));
        }
        if name.chars().count() > MAX_BOARD_NAME_CHARS {
            return Err(PhoenixError::InvalidInput(format!(
                "board name must be at most {MAX_BOARD_NAME_CHARS} characters"
            )));
        }
        check_finite_coord(self.viewport_x, "viewport_x")?;
        check_finite_coord(self.viewport_y, "viewport_y")?;
        if !self.viewport_zoom.is_finite()
            || !(MIN_VIEWPORT_ZOOM..=MAX_VIEWPORT_ZOOM).contains(&self.viewport_zoom)
        {
            return Err(PhoenixError::InvalidInput(format!(
                "viewport_zoom must be finite and in {MIN_VIEWPORT_ZOOM}..={MAX_VIEWPORT_ZOOM}"
            )));
        }
        if let Some(hex) = &self.background_hex
            && !is_valid_hex_color(hex)
        {
            return Err(PhoenixError::InvalidInput(format!(
                "background_hex `{hex}` must be #RRGGBB or #RRGGBBAA"
            )));
        }
        if self.items.len() > MAX_ITEMS_PER_BOARD {
            return Err(PhoenixError::InvalidInput(format!(
                "board may contain at most {MAX_ITEMS_PER_BOARD} items"
            )));
        }
        let mut seen_ids = HashSet::with_capacity(self.items.len());
        for item in &self.items {
            item.validate()?;
            if !seen_ids.insert(item.id.as_str()) {
                return Err(PhoenixError::InvalidInput(format!(
                    "duplicate board item id `{}`",
                    item.id
                )));
            }
        }
        Ok(())
    }

    /// Highest `z_index` currently on the board (or `0` when empty).
    pub fn max_z_index(&self) -> i32 {
        self.items.iter().map(|i| i.z_index).max().unwrap_or(0)
    }
}

/// Validates a full collection of moodboards (count cap, unique IDs, per-board invariants).
pub fn validate_boards(boards: &[Moodboard]) -> Result<()> {
    if boards.len() > MAX_BOARDS {
        return Err(PhoenixError::InvalidInput(format!(
            "at most {MAX_BOARDS} moodboards are allowed"
        )));
    }
    let mut seen_ids = HashSet::with_capacity(boards.len());
    for board in boards {
        board.validate()?;
        if !seen_ids.insert(board.id.as_str()) {
            return Err(PhoenixError::InvalidInput(format!(
                "duplicate board id `{}`",
                board.id
            )));
        }
    }
    Ok(())
}

/// Canonical path to the moodboard store inside `data_dir`.
pub fn boards_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(BOARDS_FILENAME)
}

/// Canonical path to the cross-process advisory lock file inside `data_dir`.
pub fn boards_lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join(BOARDS_LOCK_FILENAME)
}

/// Maximum wall-clock wait when acquiring `<data_dir>/.boards.json.lock`.
const BOARDS_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Acquires an exclusive cross-process file lock on `<data_dir>/.boards.json.lock` within
/// [`BOARDS_LOCK_TIMEOUT`], returning an error instead of blocking indefinitely if another
/// process holds the lock.
fn acquire_boards_lock(data_dir: &Path) -> Result<File> {
    acquire_boards_lock_with_timeout(data_dir, BOARDS_LOCK_TIMEOUT)
}

fn acquire_boards_lock_with_timeout(data_dir: &Path, timeout: Duration) -> Result<File> {
    fs::create_dir_all(data_dir)
        .map_err(|e| PhoenixError::Storage(format!("create {}: {e}", data_dir.display())))?;
    let lock_path = boards_lock_path(data_dir);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| PhoenixError::Storage(format!("open {}: {e}", lock_path.display())))?;
    let deadline = Instant::now() + timeout;
    let mut backoff = Duration::from_millis(5);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(PhoenixError::Storage(format!(
                        "timed out after {timeout:?} waiting for lock {}",
                        lock_path.display()
                    )));
                };
                if remaining.is_zero() {
                    return Err(PhoenixError::Storage(format!(
                        "timed out after {timeout:?} waiting for lock {}",
                        lock_path.display()
                    )));
                }
                std::thread::sleep(backoff.min(remaining));
                backoff = (backoff * 2).min(Duration::from_millis(25));
            }
            Err(TryLockError::Error(e)) => {
                return Err(PhoenixError::Storage(format!(
                    "lock {}: {e}",
                    lock_path.display()
                )));
            }
        }
    }
}

/// Loads all moodboards from `<data_dir>/boards.json`.
///
/// Missing files return an empty `Vec`. Corrupt, oversized, unsupported-version, or invalid files
/// return an error.
pub fn load_boards(data_dir: &Path) -> Result<Vec<Moodboard>> {
    let path = boards_file_path(data_dir);
    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(PhoenixError::Storage(format!(
                "stat {}: {err}",
                path.display()
            )));
        }
    };
    if meta.len() > MAX_BOARD_FILE_BYTES {
        return Err(PhoenixError::InvalidInput(format!(
            "{} exceeds maximum size ({MAX_BOARD_FILE_BYTES} bytes)",
            path.display()
        )));
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(PhoenixError::Storage(format!(
                "read {}: {err}",
                path.display()
            )));
        }
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let boards: Vec<Moodboard> = if bytes
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|&b| b == b'[')
    {
        serde_json::from_slice(&bytes)
            .map_err(|e| PhoenixError::InvalidInput(format!("parse boards array: {e}")))?
    } else {
        let store: MoodboardStore = serde_json::from_slice(&bytes)
            .map_err(|e| PhoenixError::InvalidInput(format!("parse boards store: {e}")))?;
        if store.version == 0 || store.version > BOARDS_SCHEMA_VERSION {
            return Err(PhoenixError::InvalidInput(format!(
                "unsupported boards.json schema version {} (supported: 1..={BOARDS_SCHEMA_VERSION})",
                store.version
            )));
        }
        store.boards
    };
    validate_boards(&boards)?;
    Ok(boards)
}

fn save_boards_unlocked(data_dir: &Path, boards: &[Moodboard]) -> Result<()> {
    validate_boards(boards)?;
    let store = MoodboardStore {
        version: BOARDS_SCHEMA_VERSION,
        boards: boards.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&store)
        .map_err(|e| PhoenixError::Storage(format!("serialize boards: {e}")))?;
    let path = boards_file_path(data_dir);
    atomic_fs::write(&path, &bytes, WriteOptions::DURABLE.create_parent())
        .map_err(|e| PhoenixError::Storage(format!("write {}: {e}", path.display())))
}

/// Validates and atomically persists `boards` to `<data_dir>/boards.json` under the sibling
/// cross-process advisory lock.
pub fn save_boards(data_dir: &Path, boards: &[Moodboard]) -> Result<()> {
    let _lock = acquire_boards_lock(data_dir)?;
    save_boards_unlocked(data_dir, boards)
}

/// Runs an atomic read-modify-write mutation over `<data_dir>/boards.json` while holding the
/// cross-process advisory lock, preserving any sibling boards written by other processes.
pub fn mutate_boards<T>(
    data_dir: &Path,
    mutate: impl FnOnce(&mut Vec<Moodboard>) -> Result<T>,
) -> Result<T> {
    let _lock = acquire_boards_lock(data_dir)?;
    let mut boards = load_boards(data_dir)?;
    let out = mutate(&mut boards)?;
    save_boards_unlocked(data_dir, &boards)?;
    Ok(out)
}

/// Atomically creates or updates a single [`Moodboard`] on disk without clobbering sibling boards
/// written by another process (such as `phoenixd` vs Suzaku Desktop). Returns the full merged
/// board list after saving.
pub fn upsert_board(data_dir: &Path, board: Moodboard) -> Result<Vec<Moodboard>> {
    board.validate()?;
    mutate_boards(data_dir, |boards| {
        if let Some(existing) = boards.iter_mut().find(|b| b.id == board.id) {
            *existing = board;
        } else {
            if boards.len() >= MAX_BOARDS {
                return Err(PhoenixError::InvalidInput(format!(
                    "at most {MAX_BOARDS} moodboards are allowed"
                )));
            }
            boards.push(board);
        }
        Ok(boards.clone())
    })
}

/// Atomically removes a single board by `board_id` without clobbering sibling boards written by
/// another process. Returns `(removed, remaining_boards)`.
pub fn delete_board_by_id(
    data_dir: &Path,
    board_id: &str,
) -> Result<(Option<Moodboard>, Vec<Moodboard>)> {
    mutate_boards(data_dir, |boards| {
        let removed = boards
            .iter()
            .position(|b| b.id == board_id)
            .map(|idx| boards.remove(idx));
        Ok((removed, boards.clone()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "phoenix-board-test-{tag}-{}-{}",
                std::process::id(),
                DIR_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create test dir");
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_item(id: &str, item_id: &str) -> BoardItem {
        BoardItem {
            id: id.to_string(),
            item_id: item_id.to_string(),
            x: 100.0,
            y: 200.0,
            width: 320.0,
            height: 240.0,
            z_index: 1,
            flip_h: false,
            grayscale: true,
            rotation_deg: 90.0,
            opacity: 0.85,
            note: Some("Lighting reference".to_string()),
            crop: None,
        }
    }

    fn sample_board(id: &str, name: &str) -> Moodboard {
        Moodboard {
            id: id.to_string(),
            name: name.to_string(),
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_005_000,
            viewport_x: -120.5,
            viewport_y: 42.25,
            viewport_zoom: 1.5,
            background_hex: Some("#1A1B1E".to_string()),
            items: vec![sample_item("bi-1", "EAGLE00001")],
        }
    }

    #[test]
    fn missing_file_loads_empty_and_atomic_save_round_trips() {
        let dir = TestDir::new("roundtrip");
        assert!(load_boards(&dir.0).expect("empty load").is_empty());

        let boards = vec![sample_board("board-1", "Character Lighting")];
        save_boards(&dir.0, &boards).expect("save boards");

        let loaded = load_boards(&dir.0).expect("load boards");
        assert_eq!(loaded, boards);

        // Overwrite leaves no sibling temp files behind.
        let mut updated = boards;
        updated[0].name = "Updated Lighting".to_string();
        updated[0].items.push(sample_item("bi-2", "EAGLE00002"));
        save_boards(&dir.0, &updated).expect("overwrite boards");
        assert_eq!(load_boards(&dir.0).expect("reload"), updated);

        let mut entries: Vec<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec![BOARDS_LOCK_FILENAME, BOARDS_FILENAME]);
    }

    #[test]
    fn per_board_upsert_and_delete_preserve_sibling_boards_and_reject_future_schema() {
        let dir = TestDir::new("merge");
        let a = sample_board("board-a", "Board A");
        let b = sample_board("board-b", "Board B");
        save_boards(&dir.0, &[a.clone(), b.clone()]).expect("seed");

        // Updating only Board A keeps Board B intact even when caller only passes Board A.
        let mut a2 = a;
        a2.name = "Board A Updated".to_string();
        let merged = upsert_board(&dir.0, a2.clone()).expect("upsert A");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].name, "Board A Updated");
        assert_eq!(merged[1].id, "board-b");

        // Deleting Board B leaves Board A intact.
        let (removed, remaining) = delete_board_by_id(&dir.0, "board-b").expect("delete B");
        assert_eq!(removed.as_ref().map(|x| x.id.as_str()), Some("board-b"));
        assert_eq!(remaining, vec![a2]);

        // Future schema version is rejected cleanly on load.
        fs::write(boards_file_path(&dir.0), r#"{"version": 99, "boards": []}"#)
            .expect("write future version");
        assert!(load_boards(&dir.0).is_err());

        fs::write(boards_file_path(&dir.0), r#"{"version": 0, "boards": []}"#)
            .expect("write zero version");
        assert!(load_boards(&dir.0).is_err());
    }

    #[test]
    fn validation_rejects_untrimmed_names_and_control_characters() {
        let leading = sample_board("b-lead", " Leading");
        assert!(leading.validate().is_err());

        let trailing = sample_board("b-trail", "Trailing ");
        assert!(trailing.validate().is_err());

        let newline_name = sample_board("b-nl", "Line1\nLine2");
        assert!(newline_name.validate().is_err());

        let nul_name = sample_board("b-nul", "Bad\0Name");
        assert!(nul_name.validate().is_err());

        // Notes allow \n and \t, but reject other control characters like \r or \x07.
        let mut ok_note = sample_board("b-ok-note", "Valid");
        ok_note.items[0].note = Some("Line 1\n\tIndented".to_string());
        assert!(ok_note.validate().is_ok());

        let mut bad_note_cr = sample_board("b-cr", "Valid");
        bad_note_cr.items[0].note = Some("Line 1\rLine 2".to_string());
        assert!(bad_note_cr.validate().is_err());

        let mut bad_note_bel = sample_board("b-bel", "Valid");
        bad_note_bel.items[0].note = Some("Bell\x07".to_string());
        assert!(bad_note_bel.validate().is_err());
    }

    #[test]
    fn validation_rejects_unsafe_ids_bad_floats_and_limits() {
        // Unsafe board id
        let bad_id = sample_board("../escape", "Bad");
        assert!(bad_id.validate().is_err());

        // Non-finite floats
        let mut nan_board = sample_board("b-nan", "NaN");
        nan_board.viewport_x = f32::NAN;
        assert!(nan_board.validate().is_err());

        let mut inf_item = sample_board("b-inf", "Inf");
        inf_item.items[0].width = f32::INFINITY;
        assert!(inf_item.validate().is_err());

        // Out-of-range zoom / opacity / extent / hex
        let mut bad_zoom = sample_board("b-zoom", "Zoom");
        bad_zoom.viewport_zoom = 0.0;
        assert!(bad_zoom.validate().is_err());

        let mut bad_opacity = sample_board("b-op", "Opacity");
        bad_opacity.items[0].opacity = 1.5;
        assert!(bad_opacity.validate().is_err());

        let mut tiny = sample_board("b-tiny", "Tiny");
        tiny.items[0].height = 4.0;
        assert!(tiny.validate().is_err());

        let mut bad_hex = sample_board("b-hex", "Hex");
        bad_hex.background_hex = Some("not-a-color".to_string());
        assert!(bad_hex.validate().is_err());

        // Duplicate item IDs
        let mut dup_items = sample_board("b-dup", "Dup");
        dup_items.items.push(sample_item("bi-1", "EAGLE00002"));
        assert!(dup_items.validate().is_err());

        // Too many items
        let mut too_many_items = sample_board("b-many", "Many");
        too_many_items.items = (0..=MAX_ITEMS_PER_BOARD)
            .map(|i| sample_item(&format!("bi-{i}"), "EAGLE00001"))
            .collect();
        assert!(too_many_items.validate().is_err());

        // Too many boards
        let too_many_boards: Vec<Moodboard> = (0..=MAX_BOARDS)
            .map(|i| Moodboard::new(format!("b-{i}"), format!("Board {i}"), 0))
            .collect();
        assert!(validate_boards(&too_many_boards).is_err());
    }

    #[test]
    fn sticky_note_sentinel_helper_sanitization_and_v1_round_trip() {
        assert!(is_valid_item_ref(BOARD_NOTE_ITEM_ID));

        let regular = sample_item("bi-img", "EAGLE00001");
        assert!(!regular.is_sticky_note());

        let sticky = BoardItem {
            id: "bi-note-1".to_string(),
            item_id: BOARD_NOTE_ITEM_ID.to_string(),
            x: 12.0,
            y: 34.0,
            width: DEFAULT_NOTE_WIDTH,
            height: DEFAULT_NOTE_HEIGHT,
            z_index: 2,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 0.9,
            note: sanitize_board_note("Line 1\r\nLine 2\x07\tindented"),
            crop: None,
        };
        assert!(sticky.is_sticky_note());
        assert_eq!(sticky.note.as_deref(), Some("Line 1\nLine 2\tindented"));
        assert!(sticky.validate().is_ok());

        // Whitespace-only or control-only text sanitizes to None.
        assert_eq!(sanitize_board_note("   \r\n\t  "), None);
        assert_eq!(sanitize_board_note("\x00\x07"), None);

        // Overlong notes truncate cleanly to MAX_BOARD_NOTE_CHARS Unicode scalar values.
        let long = "あ".repeat(MAX_BOARD_NOTE_CHARS + 50);
        let truncated = sanitize_board_note(&long).expect("non-empty");
        assert_eq!(truncated.chars().count(), MAX_BOARD_NOTE_CHARS);

        // Persists cleanly under schema v1 with exact mobile-compatible JSON.
        let dir = TestDir::new("sticky-v1");
        let mut board = Moodboard::new("board-sticky", "Notes", 1_700_000_000_000);
        board.items = vec![regular, sticky.clone()];
        save_boards(&dir.0, &[board.clone()]).expect("save sticky board");

        let raw_json = fs::read_to_string(boards_file_path(&dir.0)).expect("read boards.json");
        let parsed: serde_json::Value = serde_json::from_str(&raw_json).expect("valid json");
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["boards"][0]["items"][1]["item_id"], "board-note");

        let reloaded = load_boards(&dir.0).expect("reload sticky board");
        assert_eq!(reloaded, vec![board]);
        assert!(reloaded[0].items[1].is_sticky_note());
    }

    #[test]
    fn acquire_boards_lock_times_out_cleanly_when_contended() {
        let dir = TestDir::new("lock-timeout");
        let _held = acquire_boards_lock_with_timeout(&dir.0, Duration::from_secs(1))
            .expect("initial lock acquisition");
        let started = Instant::now();
        let err = acquire_boards_lock_with_timeout(&dir.0, Duration::from_millis(60))
            .expect_err("second lock must time out while first is held");
        assert!(
            err.to_string().contains("timed out"),
            "unexpected timeout error: {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "lock timeout should return promptly"
        );
    }

    #[test]
    fn crop_field_serde_round_trips_and_omits_when_none() {
        // Backwards-compatible v1 JSON without a "crop" field deserializes as None.
        let legacy_json = r#"{
            "id": "bi-legacy",
            "item_id": "EAGLE00001",
            "x": 10.0,
            "y": 20.0,
            "width": 200.0,
            "height": 150.0
        }"#;
        let parsed: BoardItem = serde_json::from_str(legacy_json).expect("parse legacy BoardItem");
        assert_eq!(parsed.crop, None);
        assert!(parsed.validate().is_ok());

        // Serializing a BoardItem with crop: None omits the "crop" key completely.
        let serialized_none = serde_json::to_value(&parsed).expect("serialize none");
        assert!(
            serialized_none.get("crop").is_none(),
            "crop: None must be omitted from JSON: {serialized_none}"
        );

        // Serializing a BoardItem with crop: Some(...) preserves exact u32 coordinates in boards.json v1.
        let dir = TestDir::new("crop-roundtrip");
        let crop = CropRect {
            x: 8_192,
            y: 4_096,
            w: 32_768,
            h: 49_152,
        };
        let mut board = sample_board("board-crop", "Crop Study");
        board.items[0].crop = Some(crop);
        save_boards(&dir.0, &[board.clone()]).expect("save cropped board");

        let raw = fs::read_to_string(boards_file_path(&dir.0)).expect("read boards.json");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("parse json");
        assert_eq!(json["version"], 1);
        assert_eq!(
            json["boards"][0]["items"][0]["crop"],
            serde_json::json!({ "x": 8192, "y": 4096, "w": 32768, "h": 49152 })
        );

        let loaded = load_boards(&dir.0).expect("load cropped board");
        assert_eq!(loaded, vec![board]);
    }

    #[test]
    fn validation_rejects_invalid_crops_and_cropped_sticky_notes() {
        let mut zero_w = sample_item("bi-zw", "EAGLE00001");
        zero_w.crop = Some(CropRect {
            x: 0,
            y: 0,
            w: 0,
            h: 1000,
        });
        assert!(zero_w.validate().is_err());

        let mut zero_h = sample_item("bi-zh", "EAGLE00001");
        zero_h.crop = Some(CropRect {
            x: 0,
            y: 0,
            w: 1000,
            h: 0,
        });
        assert!(zero_h.validate().is_err());

        let mut exceeds_x = sample_item("bi-ex", "EAGLE00001");
        exceeds_x.crop = Some(CropRect {
            x: CROP_UNIT / 2,
            y: 0,
            w: CROP_UNIT / 2 + 1,
            h: CROP_UNIT,
        });
        assert!(exceeds_x.validate().is_err());

        let mut exceeds_y = sample_item("bi-ey", "EAGLE00001");
        exceeds_y.crop = Some(CropRect {
            x: 0,
            y: CROP_UNIT,
            w: 1,
            h: 1,
        });
        assert!(exceeds_y.validate().is_err());

        let mut overflow_x = sample_item("bi-ov", "EAGLE00001");
        overflow_x.crop = Some(CropRect {
            x: u32::MAX,
            y: 0,
            w: 1,
            h: 1,
        });
        assert!(overflow_x.validate().is_err());

        let mut sticky_cropped = sample_item("bi-sticky", BOARD_NOTE_ITEM_ID);
        sticky_cropped.crop = Some(CropRect {
            x: 0,
            y: 0,
            w: CROP_UNIT / 2,
            h: CROP_UNIT / 2,
        });
        assert!(sticky_cropped.validate().is_err());

        // Full-frame and partial crops on regular items are valid.
        let mut valid_partial = sample_item("bi-ok", "EAGLE00001");
        valid_partial.crop = Some(CropRect {
            x: 1_000,
            y: 2_000,
            w: CROP_UNIT - 1_000,
            h: CROP_UNIT - 2_000,
        });
        assert!(valid_partial.validate().is_ok());

        let mut valid_full = sample_item("bi-full", "EAGLE00001");
        valid_full.crop = Some(CropRect::FULL);
        assert!(valid_full.validate().is_ok());
    }
}
