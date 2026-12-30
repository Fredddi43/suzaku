//! PureRef-style Reference Moodboard / Infinite Canvas Mode.
//!
//! Renders an interactive, zoomable, pannable moodboard of library items persisted atomically
//! to `<data_dir>/boards.json` via [`phoenix_core::board`]. Board mutations never modify or
//! delete library items: removing an item from a board removes only the placement.

use std::cell::{Ref, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use phoenix_core::board::{
    BOARD_NOTE_ITEM_ID, BoardItem, DEFAULT_NOTE_HEIGHT, DEFAULT_NOTE_WIDTH, MAX_BOARDS,
    MAX_COORD_ABS, MAX_ITEM_EXTENT, MAX_ITEMS_PER_BOARD, MAX_VIEWPORT_ZOOM, MIN_ITEM_EXTENT,
    MIN_UI_OPACITY, MIN_VIEWPORT_ZOOM, Moodboard, load_boards, mutate_boards, sanitize_board_note,
    upsert_board,
};
use phoenix_core::{CROP_UNIT, CropRect, FolderId, ItemEdit, ItemId, PhoenixError};
use rune::{
    Color, Cursor, Cx, Drag, El, FileDialogOptions, Key, KeyEvent, MagnifyEvent, Phase,
    PointerButton, PointerPress, PopupItem, PopupMenu, SurfaceFit, Tx, WheelEvent, col, el, icon,
    row, text,
};

use crate::assets;
use crate::board_export::{
    BoardExportError, BoardExportFormat, BoardExportItem, BoardExportProgress, BoardExportReport,
    BoardExportSnapshot, export_board_to_path_cancellable, export_board_to_path_with_progress,
    suggested_board_export_filename,
};
use crate::filter_ui::PIN_TOP;
use crate::library::BoardItemLookup;
use crate::state::{ActiveView, AuxDelivery, DesktopState, JobSlot};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_CONTROL_MEDIUM, TYPE_META, TYPE_MICRO, TYPE_MICRO_TABULAR,
    rgba,
};

/// Debounce window (seconds) before flushing continuous pan/drag/resize mutations to disk.
const AUTOSAVE_DEBOUNCE_S: f64 = 0.35;
/// Default world height for newly placed items when auto-arranged or added to a board.
const DEFAULT_ITEM_HEIGHT: f32 = 280.0;
/// Default spacing (world units) between items in auto-arrange grid layout.
const DEFAULT_GRID_GAP: f32 = 28.0;
/// Viewport fit padding in screen points.
const FIT_PADDING_PT: f32 = 56.0;
/// Screen-point prefetch margin around the visible board canvas for viewport culling.
/// Keeps cards just outside the viewport warm while panning without decoding distant cards.
const VIEWPORT_CULL_MARGIN_PT: f32 = 160.0;
/// Corner resize handle hit size in screen points.
const HANDLE_SIZE: f32 = 12.0;
/// Minimum crop edge span in `1 / CROP_UNIT` source-image units (~1.56% of image extent).
const MIN_BOARD_CROP_UNITS: u32 = 1_024;
/// Maximum number of recently viewed moodboards retained in the warm cross-board metadata cache.
const MAX_CACHED_BOARDS: usize = 4;
/// Maximum total item metadata entries retained across all cached moodboards.
const MAX_CACHED_BOARD_ITEMS: usize = 2_000;

static BOARD_ID_SEQ: AtomicU64 = AtomicU64::new(1);

enum BoardEdit<'a> {
    Rename(&'a str),
    Delete,
}

/// Corner identifier for interactive item resizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeCorner {
    Nw,
    Ne,
    Sw,
    Se,
}

impl ResizeCorner {
    fn key_suffix(self) -> &'static str {
        match self {
            Self::Nw => "nw",
            Self::Ne => "ne",
            Self::Sw => "sw",
            Self::Se => "se",
        }
    }

    fn cursor(self) -> Cursor {
        match self {
            Self::Nw | Self::Se => Cursor::ResizeNwse,
            Self::Ne | Self::Sw => Cursor::ResizeNesw,
        }
    }
}

/// Handle identifier for interactive non-destructive card cropping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropHandle {
    Nw,
    N,
    Ne,
    E,
    Se,
    S,
    Sw,
    W,
    Move,
}

impl CropHandle {
    fn key_suffix(self) -> &'static str {
        match self {
            Self::Nw => "nw",
            Self::N => "n",
            Self::Ne => "ne",
            Self::E => "e",
            Self::Se => "se",
            Self::S => "s",
            Self::Sw => "sw",
            Self::W => "w",
            Self::Move => "move",
        }
    }

    fn cursor(self) -> Cursor {
        self.cursor_for_rotation(0.0)
    }

    /// Maps this crop handle to an intuitive screen-space resize cursor by rotating its compass
    /// direction by `rotation_deg` quantized to 45° increments.
    pub fn cursor_for_rotation(self, rotation_deg: f32) -> Cursor {
        let base_idx = match self {
            Self::N => 0_i32,
            Self::Ne => 1,
            Self::E => 2,
            Self::Se => 3,
            Self::S => 4,
            Self::Sw => 5,
            Self::W => 6,
            Self::Nw => 7,
            Self::Move => return Cursor::Move,
        };
        let steps = if rotation_deg.is_finite() {
            (rotation_deg / 45.0).round() as i32
        } else {
            0
        };
        match (base_idx + steps).rem_euclid(8) {
            0 | 4 => Cursor::ResizeRow,
            1 | 5 => Cursor::ResizeNesw,
            2 | 6 => Cursor::ResizeColumn,
            _ => Cursor::ResizeNwse,
        }
    }
}

/// Active inline non-destructive crop session for one image card on a moodboard.
#[derive(Debug, Clone, PartialEq)]
pub struct BoardCropSession {
    pub board_id: String,
    pub card_id: String,
    /// Working crop rectangle in source-image `1 / CROP_UNIT` coordinates.
    pub working_crop: CropRect,
    /// Original `BoardItem::crop` when entering crop mode.
    pub original_crop: Option<CropRect>,
    /// Original card world rect `(x, y, width, height)` before entering crop mode.
    pub original_rect: (f32, f32, f32, f32),
    /// Reconstructed uncropped full-frame world rect `(x, y, width, height)` over which the
    /// source tile and crop handles are rendered.
    pub full_rect: (f32, f32, f32, f32),
    /// Snapshot of `BoardItem::flip_h` when entering crop mode.
    pub flip_h: bool,
    /// Snapshot of `BoardItem::rotation_deg` when entering crop mode.
    pub rotation_deg: f32,
}

/// Alignment modes for board items (scoped to selection when 2+ cards are selected).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardAlign {
    Left,
    CenterX,
    Right,
    Top,
    CenterY,
    Bottom,
}

impl BoardAlign {
    fn label(self) -> &'static str {
        match self {
            Self::Left => "Align Left",
            Self::CenterX => "Align Horizontal Center",
            Self::Right => "Align Right",
            Self::Top => "Align Top",
            Self::CenterY => "Align Vertical Center",
            Self::Bottom => "Align Bottom",
        }
    }
}

/// Size normalization modes for board items (preserves each item's aspect ratio).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardNormalize {
    MatchWidth,
    MatchHeight,
}

impl BoardNormalize {
    fn label(self) -> &'static str {
        match self {
            Self::MatchWidth => "Match Width",
            Self::MatchHeight => "Match Height",
        }
    }
}

/// Active pointer gesture on the moodboard canvas (keeps start values for Escape cancel).
#[derive(Debug, Clone)]
enum BoardDrag {
    Pan {
        start_vx: f32,
        start_vy: f32,
    },
    Marquee {
        start_sx: f32,
        start_sy: f32,
        cur_sx: f32,
        cur_sy: f32,
        additive: bool,
        base_selection: HashSet<String>,
        base_anchor: Option<String>,
    },
    MoveItems {
        items: HashMap<String, (f32, f32)>,
        before_snapshot: Vec<BoardItem>,
    },
    ResizeItem {
        item_id: String,
        corner: ResizeCorner,
        start_rect: (f32, f32, f32, f32),
        before_snapshot: Vec<BoardItem>,
    },
    AdjustOpacity {
        items: HashMap<String, f32>,
        before_snapshot: Vec<BoardItem>,
    },
    CropHandle {
        card_id: String,
        handle: CropHandle,
        start_crop: CropRect,
    },
}

/// Target of an open `Dialog::EditBoardNote` modal.
#[derive(Debug, Clone, PartialEq)]
pub enum BoardNoteDialogTarget {
    /// Creating a new standalone sticky note on the active board (near viewport center when
    /// `world_pos` is `None`, or at the clicked world point from the canvas context menu).
    New { world_pos: Option<(f32, f32)> },
    /// Editing the note text of an existing sticky note or image card caption.
    Existing {
        board_id: String,
        placement_id: String,
    },
}

/// Completed offscreen PNG / PDF board export outcome drained on the UI thread.
struct BoardExportOutcome {
    export_epoch: u64,
    result: Result<BoardExportReport, BoardExportError>,
}

/// Handle to an in-flight offscreen moodboard PNG / PDF export worker.
#[derive(Clone)]
struct BoardExportJob {
    format: BoardExportFormat,
    slot: JobSlot<BoardExportOutcome>,
    progress: Arc<BoardExportProgress>,
    #[cfg(test)]
    done: Arc<(Mutex<bool>, Condvar)>,
}

/// Cache key for the filtered, z-ordered visible card index list on the active moodboard.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BoardVisibleOrderKey {
    board_id: String,
    structural_rev: u64,
    item_len: usize,
    meta_generation: u64,
    hydrated_generation: u64,
    hydrated_board_id: Option<String>,
    lock_epoch: u64,
    locked_folders: Vec<FolderId>,
    live_library_present: bool,
}

/// Cached filtered, z-ordered visible item indices for `board_canvas_view` so pan/zoom/drag
/// redraws avoid O(M log M) sorting and lock filtering on every frame.
#[derive(Debug, Clone, Default)]
struct BoardVisibleOrderCache {
    key: Option<BoardVisibleOrderKey>,
    indices: Vec<usize>,
    #[cfg(test)]
    rebuild_count: u64,
}

/// Cached local library info for one `BoardItem::item_id` so 60fps canvas redraws avoid DB I/O.
#[derive(Debug, Clone)]
struct ResolvedBoardItem {
    local_id: Option<ItemId>,
    name: String,
    ext: String,
    natural_w: u32,
    natural_h: u32,
    folders: Vec<FolderId>,
    media_path: Option<PathBuf>,
    swatch: Option<(u8, u8, u8)>,
}

/// Snapshot of one dirty moodboard handed to the serialized background autosave worker.
#[derive(Clone)]
struct BoardSaveSnapshot {
    id: String,
    created_at_ms: i64,
    items: Vec<BoardItem>,
    viewport_x: f32,
    viewport_y: f32,
    viewport_zoom: f32,
    updated_at_ms: i64,
    pending_item_base: Option<Vec<BoardItem>>,
    epoch: u64,
}

/// Successful payload returned by the serialized background autosave worker.
struct BoardAutosavePayload {
    merged: Vec<Moodboard>,
    delta_queried_refs: Vec<String>,
    delta_hydrated: HashMap<String, BoardItemLookup>,
}

/// Completed background moodboard autosave result drained on the UI thread.
struct BoardAutosaveOutcome {
    /// Store epoch when the autosave was dispatched; stale outcomes are discarded.
    store_epoch: u64,
    /// Metadata generation when delta hydration ran on the worker.
    meta_generation: u64,
    /// Active board ID when delta hydration ran on the worker.
    active_board_id: Option<String>,
    /// `(board_id, saved_epoch, committed_items_if_item_edit)` for each saved board.
    saved_boards: Vec<(String, u64, Option<Vec<BoardItem>>)>,
    /// Result of locked `mutate_boards` plus optional off-thread delta hydration for remote-added
    /// unknown `item_id` references on the active board.
    result: Result<BoardAutosavePayload, String>,
}

/// Handle to the single serialized in-flight background autosave job.
#[derive(Clone)]
struct BoardAutosaveJob {
    slot: JobSlot<BoardAutosaveOutcome>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

/// Desktop moodboard UI state owned by [`DesktopState`].
#[derive(Clone, Default)]
pub struct BoardUiState {
    pub boards: Vec<Moodboard>,
    pub active_board_id: Option<String>,
    pub selected_item_ids: HashSet<String>,
    pub selection_anchor_id: Option<String>,
    /// Floating Align / Normalize / Pack popover state on the board toolbar.
    pub arrange_menu_open: bool,
    /// Floating card-opacity slider & preset popover state on the board toolbar.
    pub opacity_menu_open: bool,
    /// Floating PNG / PDF board-export popover state on the board toolbar.
    pub export_menu_open: bool,
    /// Target for an open `Dialog::EditBoardNote` modal.
    pub dialog_note_target: Option<BoardNoteDialogTarget>,
    /// Last measured canvas rect `[x, y, w, h]` in window points.
    pub canvas_rect: [f32; 4],
    /// Held Space key enables PureRef-style Space+drag canvas panning.
    pub space_panning: bool,
    /// Sidebar Boards section collapse toggle.
    pub sidebar_collapsed: bool,
    /// Target moodboard ID for open Rename/Delete moodboard dialogs.
    pub dialog_board_id: Option<String>,
    /// Selection items queued for an open New Moodboard naming dialog.
    pub dialog_board_seed_items: Vec<ItemId>,
    /// Active drag operation on the canvas.
    drag: Option<BoardDrag>,
    /// Active inline non-destructive crop session on a single image card, if any.
    pub crop_session: Option<BoardCropSession>,
    /// Monotonic timestamp when a board was last dirtied (flushed after [`AUTOSAVE_DEBOUNCE_S`]).
    dirty_since_s: Option<f64>,
    /// Consecutive autosave failures since the last successful save (drives exponential backoff).
    autosave_retry_count: u32,
    /// Earliest monotonic timestamp (`mono_s()`) at which a failed autosave may retry.
    autosave_retry_after_s: Option<f64>,
    /// Board IDs edited locally since the last flush (merged per-board on disk).
    dirty_board_ids: HashSet<String>,
    /// Monotonic counter incremented on every local moodboard edit (`mark_boards_dirty`).
    edit_epoch: u64,
    /// Per-board latest local edit epoch for currently dirty boards (`board_id -> epoch`).
    dirty_board_epochs: HashMap<String, u64>,
    /// Monotonic counter bumped whenever the board store is reloaded/replaced so stale
    /// in-flight autosave outcomes are ignored.
    autosave_store_epoch: u64,
    /// Single serialized in-flight background autosave job, if any.
    autosave_job: Option<BoardAutosaveJob>,
    /// Monotonic counter bumped when a board export is cancelled or superseded so stale
    /// outcomes are ignored and never display a toast.
    export_epoch: u64,
    /// In-flight offscreen PNG / PDF board export job, if any.
    export_job: Option<BoardExportJob>,
    /// Last `BoardExportProgress::version` painted by the UI thread.
    painted_export_progress: u64,
    /// Monotonic counter bumped whenever board item membership, order, or `z_index` changes so
    /// `visible_order_cache` invalidates without invalidating on pan/zoom/move/opacity frames.
    structural_revision: u64,
    /// Cached filtered, z-ordered visible item indices for `board_canvas_view`.
    visible_order_cache: RefCell<BoardVisibleOrderCache>,
    /// Items on disk before the first outstanding card edit, for immediate Undo.
    pending_item_bases: HashMap<String, Vec<BoardItem>>,
    /// Set when `boards.json` failed to load (e.g. corrupt or unsupported future schema) so
    /// Desktop never clobbers the unreadable file on exit or library switch.
    load_failed: bool,
    /// Test hook to override `<data_dir>` without attaching a live SQLite library.
    pub data_dir_override: Option<PathBuf>,
    /// Bounded cross-board cache of library metadata keyed by `BoardItem::item_id` (populated
    /// lazily for recently opened boards up to `MAX_CACHED_BOARDS` / `MAX_CACHED_BOARD_ITEMS`).
    item_meta_cache: HashMap<String, ResolvedBoardItem>,
    /// Recently hydrated boards at `hydrated_generation`, ordered least-recent to most-recent:
    /// `(board_id, queried_item_refs)`.
    cached_boards_lru: VecDeque<(String, HashSet<String>)>,
    /// Lightweight per-board visible-item counts (`board.id -> count`) used by the sidebar when
    /// locked folders exist so closed boards display accurate public-item badges without hydrating
    /// `item_meta_cache` or probing disk.
    visible_count_cache: HashMap<String, usize>,
    /// Monotonic generation bumped whenever library/item/folder/lock mutations make cached
    /// moodboard metadata stale.
    meta_generation: u64,
    /// Generation at which `item_meta_cache` / `cached_boards_lru` were last hydrated.
    hydrated_generation: u64,
    /// Board ID currently confirmed hydrated in `item_meta_cache` (`None` = unhydrated or loading).
    hydrated_board_id: Option<String>,
    /// In-flight async hydration request on `DesktopState::board_worker`:
    /// `(board_id, meta_generation, request_id, missing_refs)`.
    pending_hydration: Option<(String, u64, u64, HashSet<String>)>,
    /// Diagnostic count of batched SQLite hydration queries performed for moodboard metadata.
    #[cfg(test)]
    pub(crate) meta_query_count: u64,
    /// Diagnostic count of lightweight SQLite visible-count queries for sidebar board badges.
    #[cfg(test)]
    pub(crate) count_query_count: u64,
    /// Diagnostic count of background autosave jobs dispatched by `poll_board_autosave`.
    #[cfg(test)]
    pub(crate) autosave_dispatch_count: u64,
}

impl BoardUiState {
    /// Clears all selected moodboard placements and the selection anchor.
    pub fn clear_selection(&mut self) {
        self.selected_item_ids.clear();
        self.selection_anchor_id = None;
        self.opacity_menu_open = false;
    }

    /// Replaces the current moodboard selection with a single placement ID.
    pub fn select_single(&mut self, id: String) {
        self.selected_item_ids.clear();
        self.selected_item_ids.insert(id.clone());
        self.selection_anchor_id = Some(id);
    }

    /// Toggles `id` in the active moodboard selection without clearing other selected cards.
    pub fn toggle_selected(&mut self, id: String) {
        if self.selected_item_ids.remove(&id) {
            if self.selection_anchor_id.as_deref() == Some(id.as_str()) {
                self.selection_anchor_id = self.selected_item_ids.iter().next().cloned();
            }
            if self.selected_item_ids.is_empty() {
                self.opacity_menu_open = false;
            }
        } else {
            self.selected_item_ids.insert(id.clone());
            self.selection_anchor_id = Some(id);
        }
    }

    /// Returns `true` when `id` is currently selected on the active moodboard.
    pub fn is_selected(&self, id: &str) -> bool {
        self.selected_item_ids.contains(id)
    }

    /// Returns `true` when at least one placement is selected.
    pub fn has_selection(&self) -> bool {
        !self.selected_item_ids.is_empty()
    }

    /// Number of currently selected placements.
    pub fn selected_count(&self) -> usize {
        self.selected_item_ids.len()
    }

    /// Closes all floating board toolbar popovers (Align, Opacity, Export).
    pub fn close_popovers(&mut self) {
        self.arrange_menu_open = false;
        self.opacity_menu_open = false;
        self.export_menu_open = false;
    }

    /// Returns `true` when any floating board toolbar popover is currently open.
    pub fn has_open_popover(&self) -> bool {
        self.arrange_menu_open || self.opacity_menu_open || self.export_menu_open
    }

    /// Returns `true` when an inline non-destructive crop session is currently active.
    pub fn has_crop_session(&self) -> bool {
        self.crop_session.is_some()
    }

    /// Returns `true` when an offscreen PNG / PDF moodboard export is currently running.
    pub fn is_exporting(&self) -> bool {
        self.export_job.is_some()
    }

    /// Live status line and cancelling state for the global busy chip and export popover.
    pub fn export_status_chip(&self) -> Option<(String, bool)> {
        let job = self.export_job.as_ref()?;
        Some((
            job.progress.describe(job.format),
            job.progress.is_cancelled(),
        ))
    }

    /// Invalidates the cached visible z-order for canvas redraws.
    pub(crate) fn bump_structural_revision(&mut self) {
        self.structural_revision = self.structural_revision.wrapping_add(1);
    }

    /// Diagnostic count of visible z-order cache rebuilds (tests only).
    #[cfg(test)]
    pub(crate) fn visible_order_rebuild_count(&self) -> u64 {
        self.visible_order_cache.borrow().rebuild_count
    }
}

// ── Pure Canvas Geometry ───────────────────────────────────────────────────────────────────

/// Axis-aligned rectangle in board world coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldRect {
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
}

impl WorldRect {
    /// Returns `true` when two axis-aligned world rectangles intersect (inclusive of edges).
    #[inline]
    pub fn intersects(self, other: Self) -> bool {
        self.max_x >= other.min_x
            && self.min_x <= other.max_x
            && self.max_y >= other.min_y
            && self.min_y <= other.max_y
    }
}

/// Computes the visible world-space viewport rect expanded by `margin_pt` screen points on each
/// side so items just outside the visible canvas stay warm during panning while offscreen cards
/// are culled.
pub fn visible_world_viewport(
    vx: f32,
    vy: f32,
    zoom: f32,
    canvas_w: f32,
    canvas_h: f32,
    margin_pt: f32,
) -> WorldRect {
    let z = if zoom.is_finite() {
        zoom.clamp(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM)
    } else {
        1.0
    };
    let margin = margin_pt.max(0.0) / z;
    let w = canvas_w.max(1.0) / z;
    let h = canvas_h.max(1.0) / z;
    WorldRect {
        min_x: vx - margin,
        min_y: vy - margin,
        max_x: vx + w + margin,
        max_y: vy + h + margin,
    }
}

/// Computes the axis-aligned world-space bounding box of `item`, accounting for its center-pivot
/// rotation so rotated cards never pop out early at viewport edges.
pub fn board_item_world_bounds(item: &BoardItem) -> WorldRect {
    if item.rotation_deg.abs() < 1e-4 {
        return WorldRect {
            min_x: item.x,
            min_y: item.y,
            max_x: item.x + item.width,
            max_y: item.y + item.height,
        };
    }
    let hw = item.width * 0.5;
    let hh = item.height * 0.5;
    let cx = item.x + hw;
    let cy = item.y + hh;
    let (sin, cos) = item.rotation_deg.to_radians().sin_cos();
    let ex = hw * cos.abs() + hh * sin.abs();
    let ey = hw * sin.abs() + hh * cos.abs();
    WorldRect {
        min_x: cx - ex,
        min_y: cy - ey,
        max_x: cx + ex,
        max_y: cy + ey,
    }
}

/// Returns `true` when `item` (respecting rotation) overlaps the visible world `viewport`.
#[inline]
pub fn board_item_intersects_viewport(item: &BoardItem, viewport: WorldRect) -> bool {
    board_item_world_bounds(item).intersects(viewport)
}

/// Converts world `(wx, wy)` to screen-local `(sx, sy)` inside the canvas viewport.
#[inline]
pub fn world_to_screen(wx: f32, wy: f32, vx: f32, vy: f32, zoom: f32) -> (f32, f32) {
    ((wx - vx) * zoom, (wy - vy) * zoom)
}

/// Converts screen-local `(sx, sy)` inside the canvas viewport to world `(wx, wy)`.
#[inline]
pub fn screen_to_world(sx: f32, sy: f32, vx: f32, vy: f32, zoom: f32) -> (f32, f32) {
    let z = zoom.max(MIN_VIEWPORT_ZOOM);
    (sx / z + vx, sy / z + vy)
}

/// Zooms the viewport by `factor` while keeping the world point under `focus_screen` fixed.
pub fn focal_zoom(
    vx: f32,
    vy: f32,
    zoom: f32,
    factor: f32,
    focus_screen: (f32, f32),
) -> (f32, f32, f32) {
    let cur_zoom = if zoom.is_finite() {
        zoom.clamp(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM)
    } else {
        1.0
    };
    let next_zoom = if factor.is_finite() && factor > 0.0 {
        (cur_zoom * factor).clamp(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM)
    } else {
        cur_zoom
    };
    let (wx, wy) = screen_to_world(focus_screen.0, focus_screen.1, vx, vy, cur_zoom);
    let next_vx = (wx - focus_screen.0 / next_zoom).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
    let next_vy = (wy - focus_screen.1 / next_zoom).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
    (next_vx, next_vy, next_zoom)
}

/// Hit-tests a world point `(wx, wy)` against `items`, returning the index of the topmost item
/// (highest `z_index`, breaking ties by later insertion order). Respects item rotation.
#[cfg_attr(not(test), allow(dead_code))]
pub fn hit_test_item(items: &[BoardItem], wx: f32, wy: f32) -> Option<usize> {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        items[b]
            .z_index
            .cmp(&items[a].z_index)
            .then_with(|| b.cmp(&a))
    });
    for idx in order {
        let item = &items[idx];
        let cx = item.x + item.width * 0.5;
        let cy = item.y + item.height * 0.5;
        let dx = wx - cx;
        let dy = wy - cy;
        let rad = -item.rotation_deg.to_radians();
        let (sin, cos) = rad.sin_cos();
        let lx = dx * cos - dy * sin;
        let ly = dx * sin + dy * cos;
        if lx.abs() <= item.width * 0.5 && ly.abs() <= item.height * 0.5 {
            return Some(idx);
        }
    }
    None
}

/// Computes the new `(x, y, width, height)` when dragging `corner` by `(dx_world, dy_world)`.
/// Keeps the opposite corner anchored and preserves aspect ratio when `keep_aspect` is true.
pub fn apply_corner_resize(
    orig: (f32, f32, f32, f32),
    corner: ResizeCorner,
    dx_world: f32,
    dy_world: f32,
    keep_aspect: bool,
) -> (f32, f32, f32, f32) {
    let (ox, oy, ow, oh) = orig;
    if !dx_world.is_finite() || !dy_world.is_finite() || ow <= 0.0 || oh <= 0.0 {
        return orig;
    }
    let sign_x = match corner {
        ResizeCorner::Ne | ResizeCorner::Se => 1.0,
        ResizeCorner::Nw | ResizeCorner::Sw => -1.0,
    };
    let sign_y = match corner {
        ResizeCorner::Sw | ResizeCorner::Se => 1.0,
        ResizeCorner::Nw | ResizeCorner::Ne => -1.0,
    };
    let raw_w = (ow + sign_x * dx_world).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
    let raw_h = (oh + sign_y * dy_world).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
    let (new_w, new_h) = if keep_aspect {
        let aspect = (ow / oh).max(0.01);
        let scale_w = raw_w / ow;
        let scale_h = raw_h / oh;
        let scale = if (scale_w - 1.0).abs() >= (scale_h - 1.0).abs() {
            scale_w
        } else {
            scale_h
        };
        let mut w = (ow * scale).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
        let mut h = (w / aspect).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
        w = (h * aspect).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
        h = (w / aspect).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
        (w, h)
    } else {
        (raw_w, raw_h)
    };
    let new_x = match corner {
        ResizeCorner::Nw | ResizeCorner::Sw => ox + (ow - new_w),
        ResizeCorner::Ne | ResizeCorner::Se => ox,
    };
    let new_y = match corner {
        ResizeCorner::Nw | ResizeCorner::Ne => oy + (oh - new_h),
        ResizeCorner::Sw | ResizeCorner::Se => oy,
    };
    (
        new_x.clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
        new_y.clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
        new_w,
        new_h,
    )
}

/// Clamps `(raw_w, raw_h)` into `[min_extent, max_extent]` using uniform aspect-preserving
/// scaling (matching `apply_corner_resize`). Only falls back to independent-axis clamping if
/// the ratio itself exceeds `max_extent / min_extent`.
fn clamp_extents_uniform(raw_w: f32, raw_h: f32, min_extent: f32, max_extent: f32) -> (f32, f32) {
    let w = if raw_w.is_finite() && raw_w > 0.0 {
        raw_w
    } else {
        min_extent
    };
    let h = if raw_h.is_finite() && raw_h > 0.0 {
        raw_h
    } else {
        min_extent
    };
    let mut scale = 1.0_f32;
    let min_side = w.min(h);
    if min_side < min_extent {
        scale = min_extent / min_side;
    }
    let max_side = (w * scale).max(h * scale);
    if max_side > max_extent {
        scale = max_extent / w.max(h);
    }
    (
        (w * scale).clamp(min_extent, max_extent),
        (h * scale).clamp(min_extent, max_extent),
    )
}

/// Reconstructs the uncropped full-frame world rect `(x, y, width, height)` for `item` so that
/// its currently visible cropped region stays visually anchored at the exact same position and
/// rotation on the canvas.
pub fn uncropped_world_rect(item: &BoardItem) -> (f32, f32, f32, f32) {
    let oriented = item
        .crop
        .map(CropRect::clamped)
        .filter(|c| !c.is_full())
        .unwrap_or(CropRect::FULL)
        .to_oriented(0, item.flip_h);
    if oriented.is_full() {
        return (item.x, item.y, item.width, item.height);
    }
    let (ox, oy, ow, oh) = oriented.to_norm();
    let min_frac = 1.0 / CROP_UNIT as f32;
    let (full_w, full_h) = clamp_extents_uniform(
        item.width / ow.max(min_frac),
        item.height / oh.max(min_frac),
        MIN_ITEM_EXTENT,
        MAX_ITEM_EXTENT * 16.0,
    );
    let crop_cx = item.x + item.width * 0.5;
    let crop_cy = item.y + item.height * 0.5;
    let local_dx = (ox + ow * 0.5 - 0.5) * full_w;
    let local_dy = (oy + oh * 0.5 - 0.5) * full_h;
    let (sin, cos) = item.rotation_deg.to_radians().sin_cos();
    let full_cx = crop_cx - (local_dx * cos - local_dy * sin);
    let full_cy = crop_cy - (local_dx * sin + local_dy * cos);
    (
        full_cx - full_w * 0.5,
        full_cy - full_h * 0.5,
        full_w,
        full_h,
    )
}

/// Computes the clamped card world rect `(x, y, width, height)` for `crop` (in source-image
/// coordinates) relative to `full_rect`, keeping the cropped region visually locked in place
/// under both `flip_h` and `rotation_deg` while preserving aspect ratio via uniform scaling.
pub fn cropped_world_rect(
    full_rect: (f32, f32, f32, f32),
    crop: Option<CropRect>,
    flip_h: bool,
    rotation_deg: f32,
) -> (f32, f32, f32, f32) {
    let (full_x, full_y, full_w, full_h) = full_rect;
    let oriented = crop
        .map(CropRect::clamped)
        .filter(|c| !c.is_full())
        .unwrap_or(CropRect::FULL)
        .to_oriented(0, flip_h);
    let (nx, ny, nw, nh) = oriented.to_norm();
    let (new_w, new_h) =
        clamp_extents_uniform(full_w * nw, full_h * nh, MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
    let full_cx = full_x + full_w * 0.5;
    let full_cy = full_y + full_h * 0.5;
    let local_dx = (nx + nw * 0.5 - 0.5) * full_w;
    let local_dy = (ny + nh * 0.5 - 0.5) * full_h;
    let (sin, cos) = rotation_deg.to_radians().sin_cos();
    let new_cx = full_cx + (local_dx * cos - local_dy * sin);
    let new_cy = full_cy + (local_dx * sin + local_dy * cos);
    let out_x = (new_cx - new_w * 0.5).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
    let out_y = (new_cy - new_h * 0.5).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
    (out_x, out_y, new_w, new_h)
}

/// Applies a world-space pointer drag `(dx_world, dy_world)` on `handle` to `start_crop` (in
/// source-image coordinates). Projects the drag into the card's unrotated local frame and maps
/// through `CropRect::to_oriented` / `from_oriented` so dragging handles always matches the
/// visual screen edges even when `flip_h` or `rotation_deg` is active.
#[allow(clippy::too_many_arguments)]
pub fn apply_crop_handle_drag(
    start_crop: CropRect,
    handle: CropHandle,
    dx_world: f32,
    dy_world: f32,
    full_w: f32,
    full_h: f32,
    flip_h: bool,
    rotation_deg: f32,
) -> CropRect {
    let start_clamped = start_crop.clamped();
    if !dx_world.is_finite()
        || !dy_world.is_finite()
        || !full_w.is_finite()
        || !full_h.is_finite()
        || full_w <= 0.0
        || full_h <= 0.0
    {
        return start_clamped;
    }
    let (sin, cos) = (-rotation_deg.to_radians()).sin_cos();
    let dx_local = dx_world * cos - dy_world * sin;
    let dy_local = dx_world * sin + dy_world * cos;
    let du = (dx_local / full_w) * (CROP_UNIT as f32);
    let dv = (dy_local / full_h) * (CROP_UNIT as f32);

    let o = start_clamped.to_oriented(0, flip_h);
    let min_w = MIN_BOARD_CROP_UNITS.min(o.w).max(1);
    let min_h = MIN_BOARD_CROP_UNITS.min(o.h).max(1);
    let x0 = o.x;
    let y0 = o.y;
    let x1 = o.x + o.w;
    let y1 = o.y + o.h;

    let next_oriented = match handle {
        CropHandle::Move => {
            let max_x = CROP_UNIT.saturating_sub(o.w);
            let max_y = CROP_UNIT.saturating_sub(o.h);
            let nx = (x0 as f32 + du).round().clamp(0.0, max_x as f32) as u32;
            let ny = (y0 as f32 + dv).round().clamp(0.0, max_y as f32) as u32;
            CropRect {
                x: nx,
                y: ny,
                w: o.w,
                h: o.h,
            }
        }
        _ => {
            let moves_left = matches!(handle, CropHandle::W | CropHandle::Nw | CropHandle::Sw);
            let moves_right = matches!(handle, CropHandle::E | CropHandle::Ne | CropHandle::Se);
            let moves_top = matches!(handle, CropHandle::N | CropHandle::Nw | CropHandle::Ne);
            let moves_bottom = matches!(handle, CropHandle::S | CropHandle::Sw | CropHandle::Se);

            let (nx0, nx1) = if moves_left {
                let max_left = x1.saturating_sub(min_w);
                let nl = (x0 as f32 + du).round().clamp(0.0, max_left as f32) as u32;
                (nl, x1)
            } else if moves_right {
                let min_right = x0.saturating_add(min_w).min(CROP_UNIT);
                let nr = (x1 as f32 + du)
                    .round()
                    .clamp(min_right as f32, CROP_UNIT as f32) as u32;
                (x0, nr)
            } else {
                (x0, x1)
            };

            let (ny0, ny1) = if moves_top {
                let max_top = y1.saturating_sub(min_h);
                let nt = (y0 as f32 + dv).round().clamp(0.0, max_top as f32) as u32;
                (nt, y1)
            } else if moves_bottom {
                let min_bottom = y0.saturating_add(min_h).min(CROP_UNIT);
                let nb = (y1 as f32 + dv)
                    .round()
                    .clamp(min_bottom as f32, CROP_UNIT as f32) as u32;
                (y0, nb)
            } else {
                (y0, y1)
            };

            CropRect {
                x: nx0,
                y: ny0,
                w: nx1.saturating_sub(nx0),
                h: ny1.saturating_sub(ny0),
            }
            .clamped()
        }
    };

    CropRect::from_oriented(next_oriented, 0, flip_h)
}

/// Stably renumbers `z_index` across `items` to `1..=items.len()`, preserving relative stacking
/// order and preventing `i32::MAX` / `i32::MIN` saturation or overflow.
pub fn normalize_z_order(items: &mut [BoardItem]) {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        items[a]
            .z_index
            .cmp(&items[b].z_index)
            .then_with(|| a.cmp(&b))
    });
    for (rank, idx) in order.into_iter().enumerate() {
        items[idx].z_index = (rank + 1) as i32;
    }
}

/// Arranges `items` into a clean PureRef-style contact grid preserving each item's aspect ratio.
pub fn auto_arrange_grid(items: &mut [BoardItem], target_row_height: f32, gap: f32) {
    if items.is_empty() {
        return;
    }
    let row_h = target_row_height.clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
    let gap = gap.max(0.0);
    let cols = (items.len() as f32).sqrt().ceil().max(1.0) as usize;
    let mut y = 0.0_f32;
    let mut z = 1_i32;

    for row_chunk in items.chunks_mut(cols) {
        let mut x = 0.0_f32;
        for item in row_chunk.iter_mut() {
            let aspect = if item.height > 0.0 && item.width > 0.0 {
                (item.width / item.height).clamp(0.15, 6.0)
            } else {
                1.0
            };
            let w = (row_h * aspect).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
            item.x = x;
            item.y = y;
            item.width = w;
            item.height = row_h;
            item.rotation_deg = 0.0;
            item.z_index = z;
            z += 1;
            x += w + gap;
        }
        y += row_h + gap;
    }
}

/// Converts two canvas-local screen points into an axis-aligned world-space marquee rectangle.
pub fn marquee_world_rect(
    start_sx: f32,
    start_sy: f32,
    cur_sx: f32,
    cur_sy: f32,
    vx: f32,
    vy: f32,
    zoom: f32,
) -> WorldRect {
    let min_sx = start_sx.min(cur_sx);
    let max_sx = start_sx.max(cur_sx);
    let min_sy = start_sy.min(cur_sy);
    let max_sy = start_sy.max(cur_sy);
    let (min_x, min_y) = screen_to_world(min_sx, min_sy, vx, vy, zoom);
    let (max_x, max_y) = screen_to_world(max_sx, max_sy, vx, vy, zoom);
    WorldRect {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}

/// Aligns `items` along the requested edge or center axis using their world bounding boxes.
pub fn align_board_items(items: &mut [BoardItem], align: BoardAlign) {
    if items.len() < 2 {
        return;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for item in items.iter() {
        let b = board_item_world_bounds(item);
        min_x = min_x.min(b.min_x);
        min_y = min_y.min(b.min_y);
        max_x = max_x.max(b.max_x);
        max_y = max_y.max(b.max_y);
    }
    let mid_x = (min_x + max_x) * 0.5;
    let mid_y = (min_y + max_y) * 0.5;
    for item in items.iter_mut() {
        let b = board_item_world_bounds(item);
        match align {
            BoardAlign::Left => item.x += min_x - b.min_x,
            BoardAlign::CenterX => item.x += mid_x - (b.min_x + b.max_x) * 0.5,
            BoardAlign::Right => item.x += max_x - b.max_x,
            BoardAlign::Top => item.y += min_y - b.min_y,
            BoardAlign::CenterY => item.y += mid_y - (b.min_y + b.max_y) * 0.5,
            BoardAlign::Bottom => item.y += max_y - b.max_y,
        }
        item.x = item.x.clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
        item.y = item.y.clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
    }
}

/// Normalizes widths or heights across `items` to the group average while preserving aspect ratios.
pub fn normalize_board_items(items: &mut [BoardItem], mode: BoardNormalize) {
    if items.len() < 2 {
        return;
    }
    let n = items.len() as f32;
    match mode {
        BoardNormalize::MatchWidth => {
            let target_w = (items.iter().map(|i| i.width).sum::<f32>() / n)
                .clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
            for item in items.iter_mut() {
                let aspect = if item.height > 0.0 && item.width > 0.0 {
                    (item.width / item.height).clamp(0.15, 6.0)
                } else {
                    1.0
                };
                item.width = target_w;
                item.height = (target_w / aspect).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
            }
        }
        BoardNormalize::MatchHeight => {
            let target_h = (items.iter().map(|i| i.height).sum::<f32>() / n)
                .clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
            for item in items.iter_mut() {
                let aspect = if item.height > 0.0 && item.width > 0.0 {
                    (item.width / item.height).clamp(0.15, 6.0)
                } else {
                    1.0
                };
                item.height = target_h;
                item.width = (target_h * aspect).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
            }
        }
    }
}

/// Packs `items` into a non-overlapping grid anchored at `(origin_x, origin_y)` while preserving
/// each item's aspect ratio and existing `z_index`.
pub fn pack_board_items_grid(
    items: &mut [BoardItem],
    origin_x: f32,
    origin_y: f32,
    target_row_height: f32,
    gap: f32,
) {
    if items.is_empty() {
        return;
    }
    let row_h = target_row_height.clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
    let gap = gap.max(0.0);
    let cols = (items.len() as f32).sqrt().ceil().max(1.0) as usize;
    let mut y = origin_y;

    for row_chunk in items.chunks_mut(cols) {
        let mut x = origin_x;
        for item in row_chunk.iter_mut() {
            let aspect = if item.height > 0.0 && item.width > 0.0 {
                (item.width / item.height).clamp(0.15, 6.0)
            } else {
                1.0
            };
            let w = (row_h * aspect).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
            item.x = x.clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
            item.y = y.clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
            item.width = w;
            item.height = row_h;
            item.rotation_deg = 0.0;
            x += w + gap;
        }
        y += row_h + gap;
    }
}

/// Computes `(viewport_x, viewport_y, viewport_zoom)` that fits all `items` centered inside a
/// `(canvas_w, canvas_h)` viewport with `pad` points of margin.
pub fn fit_all_viewport(
    items: &[BoardItem],
    canvas_w: f32,
    canvas_h: f32,
    pad: f32,
) -> (f32, f32, f32) {
    if items.is_empty() || canvas_w <= 1.0 || canvas_h <= 1.0 {
        return (0.0, 0.0, 1.0);
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for item in items {
        min_x = min_x.min(item.x);
        min_y = min_y.min(item.y);
        max_x = max_x.max(item.x + item.width);
        max_y = max_y.max(item.y + item.height);
    }
    let bounds_w = (max_x - min_x).max(1.0);
    let bounds_h = (max_y - min_y).max(1.0);
    let avail_w = (canvas_w - 2.0 * pad).max(32.0);
    let avail_h = (canvas_h - 2.0 * pad).max(32.0);
    let zoom = (avail_w / bounds_w)
        .min(avail_h / bounds_h)
        .clamp(MIN_VIEWPORT_ZOOM, 4.0);
    let cx = (min_x + max_x) * 0.5;
    let cy = (min_y + max_y) * 0.5;
    let vx = (cx - (canvas_w * 0.5) / zoom).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
    let vy = (cy - (canvas_h * 0.5) / zoom).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
    (vx, vy, zoom)
}

/// Parses `#RRGGBB` or `#RRGGBBAA` into a Rune [`Color`].
pub fn parse_hex_color(hex: &str) -> Option<Color> {
    let rest = hex.strip_prefix('#')?;
    if rest.len() != 6 && rest.len() != 8 {
        return None;
    }
    let r = u8::from_str_radix(&rest[0..2], 16).ok()?;
    let g = u8::from_str_radix(&rest[2..4], 16).ok()?;
    let b = u8::from_str_radix(&rest[4..6], 16).ok()?;
    let a = if rest.len() == 8 {
        f32::from(u8::from_str_radix(&rest[6..8], 16).ok()?) / 255.0
    } else {
        1.0
    };
    Some(rgba(r, g, b, a))
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn fresh_id(prefix: &str) -> String {
    let seq = BOARD_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{:x}-{seq}", now_epoch_ms())
}

// ── DesktopState Integration ───────────────────────────────────────────────────────────────

impl DesktopState {
    /// Directory where `boards.json` is persisted for the active library (or test override).
    pub fn boards_data_dir(&self) -> Option<PathBuf> {
        self.board.data_dir_override.clone().or_else(|| {
            self.live_library
                .as_ref()
                .map(|lib| lib.data_dir().to_path_buf())
        })
    }

    /// Installs moodboards already parsed off the UI thread (e.g. inside `LiveLibrary::bootstrap`)
    /// and purges any stale item metadata from a previous library without reading `boards.json` on
    /// the UI thread.
    pub fn apply_loaded_boards(&mut self, loaded: Result<Vec<Moodboard>, String>) {
        self.reset_board_store_state();
        match loaded {
            Ok(boards) => {
                self.board.boards = boards;
                if let Some(active) = &self.board.active_board_id
                    && !self.board.boards.iter().any(|b| b.id == *active)
                {
                    self.board.active_board_id = None;
                }
                self.refresh_board_visible_counts();
                if self.active_view == ActiveView::Board {
                    self.ensure_active_board_cache();
                }
            }
            Err(err) => {
                self.board.load_failed = true;
                self.status_toast = Some(format!("Could not load moodboards: {err}"));
            }
        }
    }

    fn reset_board_store_state(&mut self) {
        self.cancel_board_export();
        self.purge_board_item_cache();
        self.board.bump_structural_revision();
        self.board.autosave_store_epoch = self.board.autosave_store_epoch.wrapping_add(1);
        self.board.autosave_job = None;
        self.board.dirty_since_s = None;
        self.board.autosave_retry_count = 0;
        self.board.autosave_retry_after_s = None;
        self.board.dirty_board_ids.clear();
        self.board.dirty_board_epochs.clear();
        self.board.pending_item_bases.clear();
        self.board.drag = None;
        self.board.crop_session = None;
        self.board.clear_selection();
        self.board.close_popovers();
        self.board.dialog_note_target = None;
        self.board.load_failed = false;
    }

    /// Loads moodboards from `<data_dir>/boards.json` (silently empty if not created yet) and
    /// purges any stale item metadata from a previous library. Metadata is hydrated lazily when
    /// `ActiveView::Board` is active or opened.
    pub fn load_boards_from_library(&mut self) {
        self.wait_for_in_flight_board_autosave();
        let Some(dir) = self.boards_data_dir() else {
            self.reset_board_store_state();
            return;
        };
        let loaded = load_boards(&dir).map_err(|e| e.to_string());
        self.apply_loaded_boards(loaded);
    }

    /// Immediately clears all cached moodboard item metadata and visible counts from memory and
    /// bumps the invalidation generation without running any SQLite queries. Used on app lock,
    /// library switch, and lazy mutation invalidation so locked item metadata never lingers in
    /// memory.
    pub fn purge_board_item_cache(&mut self) {
        self.board.item_meta_cache.clear();
        self.board.cached_boards_lru.clear();
        self.board.visible_count_cache.clear();
        self.board.hydrated_board_id = None;
        self.board.pending_hydration = None;
        self.board.meta_generation = self.board.meta_generation.wrapping_add(1);
        self.board_meta_generation
            .store(self.board.meta_generation, Ordering::SeqCst);
        self.board_hydration_req.fetch_add(1, Ordering::SeqCst);
    }

    /// Refreshes lightweight per-board visible-item counts (`visible_count_cache`) via a single
    /// SQLite query over `item_folders` without loading names/paths or probing disk. No-op when
    /// no boards exist, no live library is attached, or no folders are currently locked.
    pub fn refresh_board_visible_counts(&mut self) {
        self.board.visible_count_cache.clear();
        if self.board.boards.is_empty() {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let locked = self.locked_folder_ids_set();
        if locked.is_empty() {
            return;
        }
        let all_refs: Vec<String> = self
            .board
            .boards
            .iter()
            .flat_map(|b| {
                b.items
                    .iter()
                    .filter(|i| !i.is_sticky_note())
                    .map(|i| i.item_id.clone())
            })
            .collect();
        if all_refs.is_empty() {
            for b in &self.board.boards {
                let sticky_count = b.items.iter().filter(|it| it.is_sticky_note()).count();
                self.board
                    .visible_count_cache
                    .insert(b.id.clone(), sticky_count);
            }
            return;
        }
        #[cfg(test)]
        {
            self.board.count_query_count += 1;
        }
        let visible_refs = lib.visible_board_item_refs(&all_refs, &locked);
        for b in &self.board.boards {
            let count = b
                .items
                .iter()
                .filter(|it| it.is_sticky_note() || visible_refs.contains(&it.item_id))
                .count();
            self.board.visible_count_cache.insert(b.id.clone(), count);
        }
    }

    /// Marks cached moodboard item metadata stale after an item-property edit (such as rename or
    /// custom thumbnail update) that cannot change folder memberships or locked-item visibility
    /// counts. Clears `item_meta_cache` immediately and re-hydrates ONLY when `ActiveView::Board`
    /// is currently open.
    pub fn invalidate_board_item_metadata_only(&mut self) {
        self.board.item_meta_cache.clear();
        self.board.cached_boards_lru.clear();
        self.board.hydrated_board_id = None;
        self.board.pending_hydration = None;
        self.board.meta_generation = self.board.meta_generation.wrapping_add(1);
        self.board_meta_generation
            .store(self.board.meta_generation, Ordering::SeqCst);
        self.board_hydration_req.fetch_add(1, Ordering::SeqCst);
        if self.active_view == ActiveView::Board {
            self.ensure_active_board_cache();
        }
    }

    /// Marks cached moodboard item metadata and visible counts stale after a library/folder/lock
    /// mutation, purging cached entries immediately so locked items never linger in memory.
    /// Refreshes lightweight sidebar counts only when locked folders exist, and re-hydrates full
    /// item metadata ONLY when `ActiveView::Board` is currently open (and only for the active
    /// board).
    pub fn invalidate_board_item_cache(&mut self) {
        self.purge_board_item_cache();
        self.refresh_board_visible_counts();
        if self.active_view == ActiveView::Board {
            self.ensure_active_board_cache();
        }
    }

    /// Ensures `board.item_meta_cache` is hydrated for the currently active moodboard when
    /// `ActiveView::Board` is open, reusing the bounded cross-board cache on warm switches and
    /// offloading cold hydration to `board_worker` when an interactive `waker` is present.
    pub fn ensure_active_board_cache(&mut self) {
        if self.is_locked() || self.active_view != ActiveView::Board {
            return;
        }
        let Some(active_id) = self.board.active_board_id.clone() else {
            return;
        };
        let Some(board_refs) = self
            .board
            .boards
            .iter()
            .find(|b| b.id == active_id)
            .map(|b| {
                let mut seen = HashSet::new();
                let mut refs = Vec::new();
                for item in &b.items {
                    if !item.is_sticky_note() && seen.insert(item.item_id.clone()) {
                        refs.push(item.item_id.clone());
                    }
                }
                refs
            })
        else {
            return;
        };

        let meta_gen = self.board.meta_generation;
        let gen_stale = self.board.hydrated_generation != meta_gen;

        // Fast path: active board is already warm in the bounded cross-board cache at `meta_gen`.
        if !gen_stale
            && let Some(pos) = self.board.cached_boards_lru.iter().position(|(id, refs)| {
                id == &active_id && board_refs.iter().all(|r| refs.contains(r))
            })
        {
            let entry = self.board.cached_boards_lru.remove(pos).unwrap();
            self.board.cached_boards_lru.push_back(entry);
            self.board.hydrated_board_id = Some(active_id);
            if self.board.pending_hydration.take().is_some() {
                self.board_hydration_req.fetch_add(1, Ordering::SeqCst);
            }
            return;
        }

        // Only query references that are not already present or queried at `meta_gen`.
        // When `gen_stale`, re-query all active refs while keeping prior metadata visible until
        // the new async delivery lands (preventing flicker and selection loss).
        let missing_refs: Vec<String> = if gen_stale {
            board_refs.clone()
        } else {
            let already_queried: HashSet<&str> = self
                .board
                .cached_boards_lru
                .iter()
                .flat_map(|(_, refs)| refs.iter().map(String::as_str))
                .collect();
            board_refs
                .iter()
                .filter(|r| {
                    !self.board.item_meta_cache.contains_key(r.as_str())
                        && !already_queried.contains(r.as_str())
                })
                .cloned()
                .collect()
        };

        if missing_refs.is_empty() {
            if gen_stale {
                self.board.item_meta_cache.clear();
                self.board.cached_boards_lru.clear();
                self.board.hydrated_generation = meta_gen;
            }
            let ref_set: HashSet<String> = board_refs.into_iter().collect();
            self.record_cached_board(active_id.clone(), ref_set);
            self.board.hydrated_board_id = Some(active_id);
            if self.board.pending_hydration.take().is_some() {
                self.board_hydration_req.fetch_add(1, Ordering::SeqCst);
            }
            return;
        }

        // Interactive window with live library: run hydration on `board_worker` using a dedicated
        // read-only SQLite connection so switching boards never blocks the UI thread or waits on
        // `aux_conn`.
        if let (Some(lib), Some(waker)) = (self.live_library.clone(), self.waker.clone()) {
            if self.board.pending_hydration.as_ref().is_some_and(
                |(bid, pending_gen, _, req_refs)| {
                    bid == &active_id
                        && *pending_gen == meta_gen
                        && missing_refs.iter().all(|r| req_refs.contains(r))
                },
            ) {
                return;
            }
            let req_id = self.board_hydration_req.fetch_add(1, Ordering::SeqCst) + 1;
            let missing_set: HashSet<String> = missing_refs.iter().cloned().collect();
            self.board.hydrated_board_id = None;
            self.board.pending_hydration = Some((active_id.clone(), meta_gen, req_id, missing_set));
            #[cfg(test)]
            {
                self.board.meta_query_count += 1;
            }
            let current_meta_gen = Arc::clone(&self.board_meta_generation);
            let current_req = Arc::clone(&self.board_hydration_req);
            let inbox = Arc::clone(&self.aux_inbox);
            let known_paths: HashMap<ItemId, PathBuf> = self
                .item_media_paths
                .iter()
                .map(|(&id, (p, _))| (id, p.clone()))
                .collect();
            self.board_worker.submit(move || {
                struct HydrationCleanupGuard {
                    delivered: bool,
                    board_id: String,
                    meta_generation: u64,
                    request_id: u64,
                    inbox: Arc<Mutex<Vec<AuxDelivery>>>,
                    waker: Arc<dyn Fn() + Send + Sync>,
                }
                impl Drop for HydrationCleanupGuard {
                    fn drop(&mut self) {
                        if !self.delivered {
                            self.inbox.lock().unwrap_or_else(|e| e.into_inner()).push(
                                AuxDelivery::BoardHydration {
                                    board_id: std::mem::take(&mut self.board_id),
                                    meta_generation: self.meta_generation,
                                    request_id: self.request_id,
                                    queried_refs: Vec::new(),
                                    lookups: None,
                                },
                            );
                            (self.waker)();
                        }
                    }
                }
                let mut guard = HydrationCleanupGuard {
                    delivered: false,
                    board_id: active_id.clone(),
                    meta_generation: meta_gen,
                    request_id: req_id,
                    inbox: Arc::clone(&inbox),
                    waker: Arc::clone(&waker),
                };
                let is_stale = || {
                    current_meta_gen.load(Ordering::SeqCst) != meta_gen
                        || current_req.load(Ordering::SeqCst) != req_id
                };
                if is_stale() {
                    return;
                }
                let lookups = lib.try_lookup_board_items_batch_with_cache(
                    &missing_refs,
                    |id| known_paths.get(&id).cloned(),
                    is_stale,
                );
                if is_stale() {
                    return;
                }
                guard.delivered = true;
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(AuxDelivery::BoardHydration {
                        board_id: active_id,
                        meta_generation: meta_gen,
                        request_id: req_id,
                        queried_refs: board_refs,
                        lookups,
                    });
                waker();
            });
            return;
        }

        // Synchronous fallback for headless snapshots, demo mode, and deterministic unit tests
        // (`waker == None`).
        if gen_stale {
            self.board.item_meta_cache.clear();
            self.board.cached_boards_lru.clear();
            self.board.hydrated_generation = meta_gen;
        }
        self.hydrate_board_item_refs(missing_refs);
        let ref_set: HashSet<String> = board_refs.into_iter().collect();
        self.record_cached_board(active_id.clone(), ref_set);
        self.board.hydrated_board_id = Some(active_id);
        self.board.pending_hydration = None;
    }

    /// Applies an off-thread [`AuxDelivery::BoardHydration`] batch on the UI thread, dropping
    /// stale deliveries if the user switched boards, edited library metadata, or locked the app.
    pub(crate) fn apply_board_hydration_delivery(
        &mut self,
        board_id: String,
        meta_generation: u64,
        request_id: u64,
        queried_refs: Vec<String>,
        lookups: Option<HashMap<String, BoardItemLookup>>,
    ) -> bool {
        if self
            .board
            .pending_hydration
            .as_ref()
            .is_some_and(|(_, _, rid, _)| *rid == request_id)
        {
            self.board.pending_hydration = None;
        }
        let Some(lookups) = lookups else {
            return false;
        };
        if self.is_locked()
            || meta_generation != self.board.meta_generation
            || request_id != self.board_hydration_req.load(Ordering::SeqCst)
            || self.active_view != ActiveView::Board
            || self.board.active_board_id.as_deref() != Some(board_id.as_str())
        {
            return false;
        }
        if self.board.hydrated_generation != meta_generation {
            self.board.item_meta_cache.clear();
            self.board.cached_boards_lru.clear();
            self.board.hydrated_generation = meta_generation;
        }
        self.apply_board_lookups_to_cache(lookups, &queried_refs);
        let ref_set: HashSet<String> = queried_refs.into_iter().collect();
        self.record_cached_board(board_id.clone(), ref_set);
        self.board.hydrated_board_id = Some(board_id);
        true
    }

    fn record_cached_board(&mut self, board_id: String, queried_refs: HashSet<String>) {
        if self.board.hydrated_generation != self.board.meta_generation {
            self.board.item_meta_cache.clear();
            self.board.cached_boards_lru.clear();
            self.board.hydrated_generation = self.board.meta_generation;
        }
        if let Some(pos) = self
            .board
            .cached_boards_lru
            .iter()
            .position(|(id, _)| id == &board_id)
        {
            let (_, mut prev_refs) = self.board.cached_boards_lru.remove(pos).unwrap();
            prev_refs.extend(queried_refs);
            self.board
                .cached_boards_lru
                .push_back((board_id, prev_refs));
        } else {
            self.board
                .cached_boards_lru
                .push_back((board_id, queried_refs));
        }
        self.evict_board_meta_cache_if_needed();
    }

    fn evict_board_meta_cache_if_needed(&mut self) {
        while self.board.cached_boards_lru.len() > MAX_CACHED_BOARDS
            || (self.board.item_meta_cache.len() > MAX_CACHED_BOARD_ITEMS
                && self.board.cached_boards_lru.len() > 1)
        {
            let Some((_, evicted_refs)) = self.board.cached_boards_lru.pop_front() else {
                break;
            };
            for item_ref in evicted_refs {
                let still_referenced = self
                    .board
                    .cached_boards_lru
                    .iter()
                    .any(|(_, refs)| refs.contains(&item_ref));
                if !still_referenced {
                    self.board.item_meta_cache.remove(&item_ref);
                }
            }
        }
    }

    /// Returns `true` when `item` belongs to a folder currently locked in this desktop session.
    /// Standalone sticky notes are never attached to a library folder and are never locked.
    /// `locked_folders` must be sorted by `FolderId` (as returned by `locked_folder_ids_set`).
    pub fn board_item_is_locked(&self, item: &BoardItem, locked_folders: &[FolderId]) -> bool {
        if locked_folders.is_empty() || item.is_sticky_note() {
            return false;
        }
        debug_assert!(
            locked_folders.windows(2).all(|w| w[0].0 <= w[1].0),
            "locked_folders passed to board_item_is_locked must be sorted"
        );
        if let Some(meta) = self.board.item_meta_cache.get(&item.item_id) {
            return meta
                .folders
                .iter()
                .any(|f| locked_folders.binary_search_by_key(&f.0, |id| id.0).is_ok());
        }
        if let Ok(num) = item.item_id.parse::<u32>()
            && let Some(summary) = self.store.get_by_id(ItemId(num))
        {
            return summary
                .folders
                .iter()
                .any(|f| locked_folders.binary_search_by_key(&f.0, |id| id.0).is_ok());
        }
        // Fail closed for unresolved items on a live library while locked folders exist.
        self.live_library.is_some()
    }

    /// Returns a cached slice of visible (non-locked) item indices on `board` sorted stably by
    /// `(z_index, idx)`, rebuilding only when the active board, structural revision, metadata
    /// hydration, or locked-folder state changed.
    fn cached_visible_board_order<'a>(
        &'a self,
        board: &Moodboard,
        locked_folders: &[FolderId],
    ) -> Ref<'a, [usize]> {
        let cache_hit = {
            let cache = self.board.visible_order_cache.borrow();
            cache.key.as_ref().is_some_and(|k| {
                k.board_id == board.id
                    && k.structural_rev == self.board.structural_revision
                    && k.item_len == board.items.len()
                    && k.meta_generation == self.board.meta_generation
                    && k.hydrated_generation == self.board.hydrated_generation
                    && k.hydrated_board_id == self.board.hydrated_board_id
                    && k.lock_epoch == self.lock_epoch
                    && k.locked_folders.as_slice() == locked_folders
                    && k.live_library_present == self.live_library.is_some()
            })
        };
        if !cache_hit {
            let mut ordered: Vec<usize> = board
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| !self.board_item_is_locked(item, locked_folders))
                .map(|(idx, _)| idx)
                .collect();
            ordered.sort_by(|&a, &b| {
                board.items[a]
                    .z_index
                    .cmp(&board.items[b].z_index)
                    .then_with(|| a.cmp(&b))
            });
            let mut cache = self.board.visible_order_cache.borrow_mut();
            cache.key = Some(BoardVisibleOrderKey {
                board_id: board.id.clone(),
                structural_rev: self.board.structural_revision,
                item_len: board.items.len(),
                meta_generation: self.board.meta_generation,
                hydrated_generation: self.board.hydrated_generation,
                hydrated_board_id: self.board.hydrated_board_id.clone(),
                lock_epoch: self.lock_epoch,
                locked_folders: locked_folders.to_vec(),
                live_library_present: self.live_library.is_some(),
            });
            cache.indices = ordered;
            #[cfg(test)]
            {
                cache.rebuild_count += 1;
            }
        }
        Ref::map(self.board.visible_order_cache.borrow(), |c| {
            c.indices.as_slice()
        })
    }

    /// Number of currently visible (non-locked) items on a given moodboard.
    pub fn visible_items_in_board(&self, board: &Moodboard) -> usize {
        let locked = self.locked_folder_ids_set();
        if locked.is_empty() {
            return board.items.len();
        }
        // When this board is currently open and hydrated at the latest generation, compute
        // directly from `item_meta_cache`.
        if self.active_view == ActiveView::Board
            && self.board.hydrated_board_id.as_deref() == Some(board.id.as_str())
            && self.board.hydrated_generation == self.board.meta_generation
        {
            return board
                .items
                .iter()
                .filter(|it| !self.board_item_is_locked(it, &locked))
                .count();
        }
        // For closed boards on a live library while locked folders exist, read the lightweight
        // SQLite count cache (fails closed to 0 while purged, e.g. under app lock).
        if self.live_library.is_some() {
            return self
                .board
                .visible_count_cache
                .get(&board.id)
                .copied()
                .unwrap_or(0);
        }
        board
            .items
            .iter()
            .filter(|it| !self.board_item_is_locked(it, &locked))
            .count()
    }

    /// Number of currently visible (non-locked) items on the active moodboard.
    pub fn visible_board_item_count(&self) -> usize {
        self.active_board()
            .map_or(0, |board| self.visible_items_in_board(board))
    }

    /// Active moodboard (if `active_board_id` points to a loaded board).
    pub fn active_board(&self) -> Option<&Moodboard> {
        let id = self.board.active_board_id.as_deref()?;
        self.board.boards.iter().find(|b| b.id == id)
    }

    /// Mutable active moodboard.
    pub fn active_board_mut(&mut self) -> Option<&mut Moodboard> {
        let id = self.board.active_board_id.clone()?;
        self.board.boards.iter_mut().find(|b| b.id == id)
    }

    /// Returns the currently selected unlocked placement IDs on the active board in board order,
    /// pruning any IDs that disappeared or entered a locked folder.
    fn unlocked_selected_board_item_ids(&mut self) -> Vec<String> {
        if self.board.selected_item_ids.is_empty() {
            return Vec::new();
        }
        let locked = self.locked_folder_ids_set();
        let valid: Vec<String> = self
            .active_board()
            .map(|b| {
                b.items
                    .iter()
                    .filter(|it| {
                        self.board.selected_item_ids.contains(&it.id)
                            && !self.board_item_is_locked(it, &locked)
                    })
                    .map(|it| it.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        if valid.len() != self.board.selected_item_ids.len() {
            self.board.selected_item_ids = valid.iter().cloned().collect();
            if let Some(anchor) = &self.board.selection_anchor_id
                && !self.board.selected_item_ids.contains(anchor)
            {
                self.board.selection_anchor_id = valid.last().cloned();
            }
        }
        valid
    }

    /// Selects every visible (unlocked) placement on the active moodboard without touching the
    /// hidden library grid selection. Returns the number of selected board cards.
    pub fn select_all_board_items(&mut self) -> usize {
        self.cancel_board_crop();
        let locked = self.locked_folder_ids_set();
        let visible_ids: Vec<String> = self
            .active_board()
            .map(|b| {
                b.items
                    .iter()
                    .filter(|it| !self.board_item_is_locked(it, &locked))
                    .map(|it| it.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let count = visible_ids.len();
        self.board.selection_anchor_id = visible_ids.last().cloned();
        self.board.selected_item_ids = visible_ids.into_iter().collect();
        count
    }

    /// Cancels any active pointer drag on the moodboard canvas, restoring starting coordinates or
    /// selection. Returns `true` when an active drag was cancelled.
    pub fn cancel_active_board_drag(&mut self) -> bool {
        let Some(drag) = self.board.drag.take() else {
            return false;
        };
        match drag {
            BoardDrag::Pan { start_vx, start_vy } => {
                if let Some(board) = self.active_board_mut() {
                    board.viewport_x = start_vx;
                    board.viewport_y = start_vy;
                }
            }
            BoardDrag::Marquee {
                base_selection,
                base_anchor,
                ..
            } => {
                self.board.selected_item_ids = base_selection;
                self.board.selection_anchor_id = base_anchor;
            }
            BoardDrag::MoveItems { items, .. } => {
                if let Some(board) = self.active_board_mut() {
                    for it in &mut board.items {
                        if let Some(&(start_x, start_y)) = items.get(&it.id) {
                            it.x = start_x;
                            it.y = start_y;
                        }
                    }
                }
            }
            BoardDrag::ResizeItem {
                item_id,
                start_rect,
                ..
            } => {
                if let Some(board) = self.active_board_mut()
                    && let Some(it) = board.items.iter_mut().find(|it| it.id == item_id)
                {
                    it.x = start_rect.0;
                    it.y = start_rect.1;
                    it.width = start_rect.2;
                    it.height = start_rect.3;
                }
            }
            BoardDrag::AdjustOpacity { items, .. } => {
                if let Some(board) = self.active_board_mut() {
                    for it in &mut board.items {
                        if let Some(&start_opacity) = items.get(&it.id) {
                            it.opacity = start_opacity;
                        }
                    }
                }
            }
            BoardDrag::CropHandle {
                card_id,
                start_crop,
                ..
            } => {
                if let Some(session) = self.board.crop_session.as_mut()
                    && session.card_id == card_id
                {
                    session.working_crop = start_crop;
                }
            }
        }
        true
    }

    /// Cancels an active inline moodboard crop session without modifying the card. Returns `true`
    /// when a crop session was active.
    pub fn cancel_board_crop(&mut self) -> bool {
        if matches!(self.board.drag, Some(BoardDrag::CropHandle { .. })) {
            self.board.drag = None;
        }
        self.board.crop_session.take().is_some()
    }

    /// Starts an inline non-destructive crop session on the single selected unlocked image card.
    /// Blocked in Read-Only Mode, when `boards.json` failed to load, or on sticky notes / multi-item
    /// selections.
    pub fn begin_board_crop(&mut self) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        if self.board.load_failed || self.is_locked() || self.active_view != ActiveView::Board {
            return false;
        }
        let selected_ids = self.unlocked_selected_board_item_ids();
        if selected_ids.len() != 1 {
            return false;
        }
        let target_id = &selected_ids[0];
        let Some((board_id, item)) = self.active_board().and_then(|board| {
            let it = board.items.iter().find(|it| &it.id == target_id)?;
            Some((board.id.clone(), it.clone()))
        }) else {
            return false;
        };
        if item.is_sticky_note() {
            return false;
        }
        self.cancel_active_board_drag();
        self.board.close_popovers();
        let working_crop = item
            .crop
            .map(CropRect::clamped)
            .filter(|c| !c.is_full())
            .unwrap_or(CropRect::FULL);
        let original_rect = (item.x, item.y, item.width, item.height);
        let full_rect = uncropped_world_rect(&item);
        self.board.crop_session = Some(BoardCropSession {
            board_id,
            card_id: item.id,
            working_crop,
            original_crop: item.crop,
            original_rect,
            full_rect,
            flip_h: item.flip_h,
            rotation_deg: item.rotation_deg,
        });
        true
    }

    /// Toggles inline non-destructive crop mode: cancels when active, otherwise enters crop mode
    /// on the single selected unlocked image card.
    pub fn toggle_board_crop(&mut self) -> bool {
        if self.board.crop_session.is_some() {
            self.cancel_board_crop()
        } else {
            self.begin_board_crop()
        }
    }

    /// Resets the working crop box inside an active crop session back to full frame without
    /// leaving crop mode.
    pub fn reset_active_crop_session_rect(&mut self) -> bool {
        let Some(session) = self.board.crop_session.as_mut() else {
            return false;
        };
        if session.working_crop.is_full() {
            return false;
        }
        session.working_crop = CropRect::FULL;
        true
    }

    /// Commits the active inline crop session onto the card, normalizing full-frame crops to
    /// `None`, scaling/positioning the card proportionally within valid bounds, recording undo,
    /// and marking the board dirty.
    pub fn commit_board_crop(&mut self) -> bool {
        if matches!(self.board.drag, Some(BoardDrag::CropHandle { .. })) {
            self.board.drag = None;
        }
        let Some(session) = self.board.crop_session.take() else {
            return false;
        };
        if self.reject_if_read_only("edit moodboards")
            || self.board.load_failed
            || self.is_locked()
            || self.active_view != ActiveView::Board
        {
            return false;
        }
        if self.board.active_board_id.as_deref() != Some(session.board_id.as_str()) {
            return false;
        }
        let locked = self.locked_folder_ids_set();
        let clamped = session.working_crop.clamped();
        let next_crop = (!clamped.is_full()).then_some(clamped);
        let normalized_original = session
            .original_crop
            .map(CropRect::clamped)
            .filter(|c| !c.is_full());
        if next_crop == session.original_crop
            && (session.original_crop.is_none() || next_crop == normalized_original)
        {
            return false;
        }

        let target_ok = self.active_board().is_some_and(|board| {
            board.items.iter().any(|it| {
                it.id == session.card_id
                    && !it.is_sticky_note()
                    && !self.board_item_is_locked(it, &locked)
                    && it.crop == session.original_crop
                    && it.flip_h == session.flip_h
                    && (it.rotation_deg - session.rotation_deg).abs() < 1e-4
                    && (it.x - session.original_rect.0).abs() < 1e-3
                    && (it.y - session.original_rect.1).abs() < 1e-3
                    && (it.width - session.original_rect.2).abs() < 1e-3
                    && (it.height - session.original_rect.3).abs() < 1e-3
            })
        });
        if !target_ok {
            return false;
        }

        let (nx, ny, nw, nh) = cropped_world_rect(
            session.full_rect,
            next_crop,
            session.flip_h,
            session.rotation_deg,
        );

        let (board_id, before_items, after_items) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let Some(item) = board.items.iter_mut().find(|it| it.id == session.card_id) else {
                return false;
            };
            item.x = nx;
            item.y = ny;
            item.width = nw;
            item.height = nh;
            item.crop = next_crop;
            (board.id.clone(), before_items, board.items.clone())
        };

        self.record_board_items_undo(
            if next_crop.is_some() {
                "Crop card"
            } else {
                "Reset crop"
            },
            board_id,
            before_items,
            after_items,
        );
        self.mark_boards_dirty();
        self.status_toast = Some(if next_crop.is_some() {
            "Cropped card".to_string()
        } else {
            "Reset card crop".to_string()
        });
        true
    }

    /// Resets the crop on the single selected unlocked image card back to full-frame (`None`),
    /// restoring proportional uncropped bounds clamped to valid limits, recording undo, and
    /// marking dirty.
    pub fn reset_selected_board_item_crop(&mut self) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        if self.board.load_failed || self.is_locked() {
            return false;
        }
        let selected_ids = self.unlocked_selected_board_item_ids();
        if selected_ids.len() != 1 {
            return false;
        }
        let target_id = selected_ids[0].clone();
        self.cancel_board_crop();

        let (board_id, before_items, after_items) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let Some(item) = board.items.iter_mut().find(|it| it.id == target_id) else {
                return false;
            };
            if item.is_sticky_note() || item.crop.is_none() {
                return false;
            }
            let full_rect = uncropped_world_rect(item);
            let (nx, ny, nw, nh) =
                cropped_world_rect(full_rect, None, item.flip_h, item.rotation_deg);
            item.x = nx;
            item.y = ny;
            item.width = nw;
            item.height = nh;
            item.crop = None;
            (board.id.clone(), before_items, board.items.clone())
        };

        self.record_board_items_undo("Reset crop", board_id, before_items, after_items);
        self.mark_boards_dirty();
        self.status_toast = Some("Reset card crop".to_string());
        true
    }

    /// Records a single-step moodboard undo entry when `before != after`.
    fn record_board_items_undo(
        &mut self,
        label: impl Into<String>,
        board_id: String,
        before: Vec<BoardItem>,
        after: Vec<BoardItem>,
    ) {
        if before == after {
            return;
        }
        if self.boards_data_dir().is_some() {
            self.board
                .pending_item_bases
                .entry(board_id.clone())
                .or_insert_with(|| before.clone());
        }
        let before_snap = crate::undo::BoardItemsSnapshot::new(before);
        let after_snap = crate::undo::BoardItemsSnapshot::new(after);
        self.record_undo(
            label,
            crate::undo::Edit::BoardItems {
                board_id: board_id.clone(),
                items: before_snap,
            },
            crate::undo::Edit::BoardItems {
                board_id,
                items: after_snap,
            },
        );
    }

    /// Only replay a history step against the placements it actually recorded. A different
    /// client can edit a board between autosave and Undo, even in the same millisecond.
    pub(crate) fn apply_board_items_snapshot(
        &mut self,
        board_id: &str,
        expected: &[BoardItem],
        items: &[BoardItem],
    ) -> bool {
        self.cancel_board_crop();
        if self.prefs.read_only_mode || self.board.load_failed || self.is_locked() {
            return false;
        }
        // Wait for any in-flight debounced autosave so Undo/Redo reconciles against the latest
        // committed `pending_item_bases` without racing the autosave worker.
        self.wait_for_in_flight_board_autosave();
        let Some(index) = self.board.boards.iter().position(|b| b.id == board_id) else {
            return false;
        };
        let board = &self.board.boards[index];
        if board.items != expected || self.board.drag.is_some() {
            self.status_toast =
                Some("The moodboard has changed. Its current cards were kept.".into());
            return false;
        }
        let locked = self.locked_folder_ids_set();
        if !locked.is_empty() {
            let prior: HashMap<_, _> = expected.iter().map(|it| (&it.id, it)).collect();
            let next: HashMap<_, _> = items.iter().map(|it| (&it.id, it)).collect();
            let changed: Vec<_> = expected
                .iter()
                .chain(items)
                .filter(|it| prior.get(&it.id) != next.get(&it.id))
                .collect();
            let blocked = if let Some(lib) = &self.live_library {
                let refs: Vec<_> = changed
                    .iter()
                    .filter(|it| !it.is_sticky_note())
                    .map(|it| it.item_id.clone())
                    .collect();
                if refs.is_empty() {
                    false
                } else {
                    let visible = lib.visible_board_item_refs(&refs, &locked);
                    refs.iter().any(|id| !visible.contains(id))
                }
            } else {
                changed
                    .iter()
                    .any(|it| self.board_item_is_locked(it, &locked))
            };
            if blocked {
                self.status_toast =
                    Some("Unlock the affected cards before changing this moodboard.".into());
                return false;
            }
        }
        let now = now_epoch_ms();
        if let Some(dir) = self.boards_data_dir() {
            let base = self
                .board
                .pending_item_bases
                .get(board_id)
                .map_or(expected, Vec::as_slice);
            let saved = mutate_boards(&dir, |boards| {
                let current = boards
                    .iter_mut()
                    .find(|b| {
                        b.id == board_id
                            && b.created_at_ms == board.created_at_ms
                            && b.items == base
                    })
                    .ok_or_else(|| {
                        PhoenixError::InvalidInput("moodboard changed elsewhere".into())
                    })?;
                current.items = items.to_vec();
                current.updated_at_ms = now.max(current.updated_at_ms.saturating_add(1));
                if self.board.dirty_board_ids.contains(board_id) {
                    current.viewport_x = board.viewport_x;
                    current.viewport_y = board.viewport_y;
                    current.viewport_zoom = board.viewport_zoom;
                }
                Ok(current.clone())
            });
            match saved {
                Ok(current) => self.board.boards[index] = current,
                Err(e) => {
                    self.status_toast = Some(format!("Could not update moodboard: {e}"));
                    return false;
                }
            }
        } else {
            self.board.boards[index].items = items.to_vec();
            self.board.boards[index].updated_at_ms = now;
        }
        self.board.pending_item_bases.remove(board_id);
        self.board.dirty_board_ids.remove(board_id);
        self.board.dirty_board_epochs.remove(board_id);
        self.board.bump_structural_revision();
        if self.board.dirty_board_ids.is_empty() {
            self.board.dirty_since_s = None;
        }
        let board = &self.board.boards[index];
        if self.board.active_board_id.as_deref() == Some(board_id) {
            let valid_ids: HashSet<String> = board.items.iter().map(|it| it.id.clone()).collect();
            self.board
                .selected_item_ids
                .retain(|id| valid_ids.contains(id));
            if let Some(anchor) = &self.board.selection_anchor_id
                && !self.board.selected_item_ids.contains(anchor)
            {
                self.board.selection_anchor_id =
                    self.board.selected_item_ids.iter().next().cloned();
            }
        }
        self.refresh_board_visible_counts();
        if self.active_view == ActiveView::Board
            && self.board.active_board_id.as_deref() == Some(board_id)
        {
            self.ensure_active_board_cache();
        }
        true
    }

    /// Marks the active moodboard dirty for debounced per-board atomic merge to disk.
    pub fn mark_boards_dirty(&mut self) {
        let now = now_epoch_ms();
        let active_id = if let Some(board) = self.active_board_mut() {
            board.updated_at_ms = now;
            Some(board.id.clone())
        } else {
            None
        };
        if let Some(id) = active_id {
            self.board.edit_epoch = self.board.edit_epoch.wrapping_add(1);
            let epoch = self.board.edit_epoch;
            self.board.dirty_board_ids.insert(id.clone());
            self.board.dirty_board_epochs.insert(id, epoch);
            self.board.dirty_since_s = Some(crate::tap_debounce::mono_s());
            self.board.autosave_retry_count = 0;
            self.board.autosave_retry_after_s = None;
        }
    }

    /// Returns the remaining wait before the next debounced moodboard autosave should dispatch,
    /// so `on_poll` can schedule `tx.wake_after` without spinning.
    pub fn poll_board_autosave_wait(&self) -> Option<std::time::Duration> {
        if self.board.drag.is_some()
            || self.board.autosave_job.is_some()
            || self.prefs.read_only_mode
            || self.board.load_failed
        {
            return None;
        }
        let since = self.board.dirty_since_s?;
        let now = crate::tap_debounce::mono_s();
        let debounce_rem = (AUTOSAVE_DEBOUNCE_S - (now - since).max(0.0)).max(0.0);
        let retry_rem = self
            .board
            .autosave_retry_after_s
            .map_or(0.0, |after| (after - now).max(0.0));
        let remaining = debounce_rem.max(retry_rem).max(0.01);
        Some(std::time::Duration::from_secs_f64(remaining))
    }

    /// Blocks until any in-flight background autosave worker finishes and reconciles its result.
    /// Used at lifecycle boundaries (`flush_dirty_boards_save`, quit, library switch, Undo/Redo,
    /// rename/delete, reload), so it drains unconditionally even if a pointer drag was active.
    fn wait_for_in_flight_board_autosave(&mut self) {
        if let Some(job) = self.board.autosave_job.clone() {
            let (lock, cvar) = &*job.done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                finished = cvar.wait(finished).unwrap_or_else(|e| e.into_inner());
            }
            drop(finished);
            self.drain_board_autosave_inner(true);
        }
    }

    /// Snapshots all currently dirty boards (with per-board dirty epochs and optimistic
    /// `pending_item_bases`) for either background or synchronous persistence.
    fn snapshot_dirty_boards(&self) -> Vec<BoardSaveSnapshot> {
        self.board
            .dirty_board_ids
            .iter()
            .filter_map(|id| {
                let local = self.board.boards.iter().find(|b| b.id == *id)?;
                let epoch = self.board.dirty_board_epochs.get(id).copied().unwrap_or(0);
                Some(BoardSaveSnapshot {
                    id: local.id.clone(),
                    created_at_ms: local.created_at_ms,
                    items: local.items.clone(),
                    viewport_x: local.viewport_x,
                    viewport_y: local.viewport_y,
                    viewport_zoom: local.viewport_zoom,
                    updated_at_ms: local.updated_at_ms,
                    pending_item_base: self.board.pending_item_bases.get(id).cloned(),
                    epoch,
                })
            })
            .collect()
    }

    /// Executes the cross-process locked per-board merge against `<dir>/boards.json`.
    fn run_boards_save_snapshots(
        dir: &std::path::Path,
        snapshots: &[BoardSaveSnapshot],
    ) -> phoenix_core::Result<Vec<Moodboard>> {
        mutate_boards(dir, |boards| {
            for snap in snapshots {
                let current = boards
                    .iter_mut()
                    .find(|b| b.id == snap.id && b.created_at_ms == snap.created_at_ms)
                    .ok_or_else(|| {
                        PhoenixError::InvalidInput("moodboard removed elsewhere".into())
                    })?;
                if let Some(base) = &snap.pending_item_base {
                    if current.items != *base {
                        return Err(PhoenixError::InvalidInput(
                            "moodboard changed elsewhere".into(),
                        ));
                    }
                    current.items.clone_from(&snap.items);
                }
                current.viewport_x = snap.viewport_x;
                current.viewport_y = snap.viewport_y;
                current.viewport_zoom = snap.viewport_zoom;
                current.updated_at_ms = snap
                    .updated_at_ms
                    .max(current.updated_at_ms.saturating_add(1));
            }
            Ok(boards.clone())
        })
    }

    /// Reconciles a completed `mutate_boards` save on the UI thread using per-board dirty epochs
    /// and delta cache updates (never clearing `item_meta_cache` or querying SQLite when board
    /// item memberships did not change).
    fn reconcile_saved_boards(
        &mut self,
        merged: Vec<Moodboard>,
        saved_boards: Vec<(String, u64, Option<Vec<BoardItem>>)>,
        delta_queried_refs: Vec<String>,
        delta_hydrated: HashMap<String, BoardItemLookup>,
        delta_meta_generation: u64,
        delta_active_board_id: Option<String>,
    ) {
        for (id, saved_epoch, saved_items) in saved_boards {
            let current_epoch = self.board.dirty_board_epochs.get(&id).copied();
            if current_epoch == Some(saved_epoch) {
                self.board.dirty_board_ids.remove(&id);
                self.board.dirty_board_epochs.remove(&id);
                self.board.pending_item_bases.remove(&id);
            } else if current_epoch.is_some()
                && let Some(committed_items) = saved_items
            {
                let local_matches_committed = self
                    .board
                    .boards
                    .iter()
                    .find(|b| b.id == id)
                    .is_some_and(|b| b.items == committed_items);
                if local_matches_committed {
                    self.board.pending_item_bases.remove(&id);
                } else if self.board.pending_item_bases.contains_key(&id) {
                    self.board.pending_item_bases.insert(id, committed_items);
                }
            }
        }

        let old_boards = std::mem::take(&mut self.board.boards);
        let mut old_by_id: HashMap<String, Moodboard> = old_boards
            .iter()
            .cloned()
            .map(|b| (b.id.clone(), b))
            .collect();

        let mut new_boards = Vec::with_capacity(merged.len());
        let mut seen_ids = HashSet::with_capacity(merged.len());
        for mut disk_board in merged {
            seen_ids.insert(disk_board.id.clone());
            if self.board.dirty_board_ids.contains(&disk_board.id)
                && let Some(local) = old_by_id.remove(&disk_board.id)
                && local.created_at_ms == disk_board.created_at_ms
            {
                // Keep `disk_board.name` (preserving concurrent remote renames), while keeping
                // newer local viewport coordinates and any newer in-flight local card layout.
                if self.board.pending_item_bases.contains_key(&disk_board.id) {
                    disk_board.items = local.items;
                }
                disk_board.viewport_x = local.viewport_x;
                disk_board.viewport_y = local.viewport_y;
                disk_board.viewport_zoom = local.viewport_zoom;
                disk_board.updated_at_ms = local.updated_at_ms.max(disk_board.updated_at_ms);
            }
            new_boards.push(disk_board);
        }
        for (id, local) in old_by_id {
            if self.board.dirty_board_ids.contains(&id) && !seen_ids.contains(&id) {
                new_boards.push(local);
            }
        }

        let refs_changed = boards_item_refs_changed(&old_boards, &new_boards);
        self.board.boards = new_boards;
        self.board.bump_structural_revision();
        if let Some(active) = &self.board.active_board_id
            && !self.board.boards.iter().any(|b| b.id == *active)
        {
            self.board.active_board_id = None;
        }
        if let Some(session) = &self.board.crop_session {
            let still_valid = self
                .board
                .boards
                .iter()
                .find(|b| b.id == session.board_id)
                .and_then(|b| b.items.iter().find(|it| it.id == session.card_id))
                .is_some_and(|it| {
                    !it.is_sticky_note()
                        && it.crop == session.original_crop
                        && it.flip_h == session.flip_h
                        && (it.rotation_deg - session.rotation_deg).abs() < 1e-4
                        && (it.x - session.original_rect.0).abs() < 1e-3
                        && (it.y - session.original_rect.1).abs() < 1e-3
                        && (it.width - session.original_rect.2).abs() < 1e-3
                        && (it.height - session.original_rect.3).abs() < 1e-3
                });
            if !still_valid {
                self.cancel_board_crop();
            }
        }
        if !self.board.dirty_board_ids.is_empty() && self.board.dirty_since_s.is_none() {
            self.board.dirty_since_s = Some(crate::tap_debounce::mono_s());
        }

        if refs_changed {
            if !delta_queried_refs.is_empty()
                && !self.is_locked()
                && delta_meta_generation == self.board.meta_generation
            {
                if self.board.hydrated_generation != delta_meta_generation {
                    self.board.item_meta_cache.clear();
                    self.board.cached_boards_lru.clear();
                    self.board.hydrated_generation = delta_meta_generation;
                }
                self.apply_board_lookups_to_cache(delta_hydrated, &delta_queried_refs);
                if let Some(active_id) = delta_active_board_id
                    && self.board.active_board_id.as_deref() == Some(active_id.as_str())
                {
                    let active_refs: HashSet<String> = self
                        .board
                        .boards
                        .iter()
                        .find(|b| b.id == active_id)
                        .into_iter()
                        .flat_map(|b| b.items.iter().map(|i| i.item_id.clone()))
                        .collect();
                    self.record_cached_board(active_id.clone(), active_refs);
                    self.board.hydrated_board_id = Some(active_id);
                }
            }
            if !self.is_locked() {
                if !self.locked_folder_ids_set().is_empty() {
                    self.refresh_board_visible_counts();
                }
                if self.active_view == ActiveView::Board {
                    self.ensure_active_board_cache();
                }
            }
        }
    }

    /// Drains a completed background moodboard autosave job on the UI thread, reconciling
    /// per-board dirty epochs and applying any off-thread delta hydration without blocking.
    /// Defers during an active canvas drag on per-frame polls so drag geometry is never disturbed.
    pub fn drain_board_autosave(&mut self) -> bool {
        self.drain_board_autosave_inner(false)
    }

    fn drain_board_autosave_inner(&mut self, allow_during_drag: bool) -> bool {
        if !allow_during_drag && self.board.drag.is_some() {
            return false;
        }
        let Some(outcome) = self
            .board
            .autosave_job
            .as_ref()
            .and_then(|job| job.slot.lock().ok()?.take())
        else {
            return false;
        };
        self.board.autosave_job = None;
        if outcome.store_epoch != self.board.autosave_store_epoch {
            return false;
        }
        match outcome.result {
            Ok(BoardAutosavePayload {
                merged,
                delta_queried_refs,
                delta_hydrated,
            }) => {
                self.board.autosave_retry_count = 0;
                self.board.autosave_retry_after_s = None;
                #[cfg(test)]
                if !delta_queried_refs.is_empty() {
                    self.board.meta_query_count += 1;
                }
                self.reconcile_saved_boards(
                    merged,
                    outcome.saved_boards,
                    delta_queried_refs,
                    delta_hydrated,
                    outcome.meta_generation,
                    outcome.active_board_id,
                );
            }
            Err(err) => {
                self.status_toast = Some(format!("Could not save moodboards: {err}"));
                self.arm_board_autosave_retry();
            }
        }
        true
    }

    fn arm_board_autosave_retry(&mut self) {
        if self.board.dirty_board_ids.is_empty()
            || self.prefs.read_only_mode
            || self.board.load_failed
        {
            return;
        }
        const MAX_BOARD_AUTOSAVE_RETRIES: u32 = 6;
        const AUTOSAVE_RETRY_BASE_S: f64 = 2.0;
        const AUTOSAVE_RETRY_MAX_S: f64 = 60.0;
        if self.board.autosave_retry_count >= MAX_BOARD_AUTOSAVE_RETRIES {
            self.board.dirty_since_s = None;
            self.board.autosave_retry_after_s = None;
            return;
        }
        self.board.autosave_retry_count = self.board.autosave_retry_count.saturating_add(1);
        let exp = (self.board.autosave_retry_count - 1).min(5);
        let delay = (AUTOSAVE_RETRY_BASE_S * f64::from(1u32 << exp)).min(AUTOSAVE_RETRY_MAX_S);
        let now = crate::tap_debounce::mono_s();
        self.board.dirty_since_s = Some(now);
        self.board.autosave_retry_after_s = Some(now + delay);
    }

    /// Flushes ONLY locally dirtied moodboards via cross-process locked per-board upsert so
    /// unmodified sibling boards written by `phoenixd` are never clobbered. Acts as a synchronous
    /// barrier at lifecycle boundaries (exit, library switch, board switch, dialogs): waits for
    /// any in-flight background autosave before flushing remaining dirty boards.
    pub fn flush_dirty_boards_save(&mut self) -> bool {
        self.wait_for_in_flight_board_autosave();
        if self.board.dirty_since_s.is_none() && self.board.dirty_board_ids.is_empty() {
            return true;
        }
        self.board.dirty_since_s = None;
        if self.prefs.read_only_mode || self.board.load_failed {
            return false;
        }
        let Some(dir) = self.boards_data_dir() else {
            self.board.dirty_board_ids.clear();
            self.board.dirty_board_epochs.clear();
            self.board.pending_item_bases.clear();
            return true;
        };
        let snapshots = self.snapshot_dirty_boards();
        if snapshots.is_empty() {
            self.board.dirty_board_ids.clear();
            self.board.dirty_board_epochs.clear();
            self.board.pending_item_bases.clear();
            return true;
        }
        let saved_boards: Vec<(String, u64, Option<Vec<BoardItem>>)> = snapshots
            .iter()
            .map(|s| {
                (
                    s.id.clone(),
                    s.epoch,
                    s.pending_item_base.as_ref().map(|_| s.items.clone()),
                )
            })
            .collect();
        // A failed or stale save must neither drop the dirty flag nor replace a newer
        // layout. Apply the whole pending set atomically, preserving concurrent renames.
        match Self::run_boards_save_snapshots(&dir, &snapshots) {
            Ok(merged) => {
                self.board.autosave_retry_count = 0;
                self.board.autosave_retry_after_s = None;
                let meta_gen = self.board.meta_generation;
                let active_id = self.board.active_board_id.clone();
                self.reconcile_saved_boards(
                    merged,
                    saved_boards,
                    Vec::new(),
                    HashMap::new(),
                    meta_gen,
                    active_id,
                );
            }
            Err(err) => {
                self.status_toast = Some(format!("Could not save moodboards: {err}"));
                self.arm_board_autosave_retry();
                return false;
            }
        }
        true
    }

    /// Dispatches debounced moodboard edits to the serialized background autosave worker from the
    /// frame poll hook without blocking the UI thread on `.boards.json.lock`, durable fsyncs, or
    /// SQLite/disk hydration.
    pub fn poll_board_autosave(&mut self) -> bool {
        if self.board.drag.is_some() || self.board.autosave_job.is_some() {
            return false;
        }
        let Some(since) = self.board.dirty_since_s else {
            return false;
        };
        let now = crate::tap_debounce::mono_s();
        if let Some(retry_after) = self.board.autosave_retry_after_s
            && now < retry_after
        {
            return false;
        }
        if now - since < AUTOSAVE_DEBOUNCE_S {
            return false;
        }
        self.board.dirty_since_s = None;
        self.board.autosave_retry_after_s = None;
        if self.prefs.read_only_mode || self.board.load_failed {
            return false;
        }
        let Some(dir) = self.boards_data_dir() else {
            self.board.dirty_board_ids.clear();
            self.board.dirty_board_epochs.clear();
            self.board.pending_item_bases.clear();
            return true;
        };
        let snapshots = self.snapshot_dirty_boards();
        if snapshots.is_empty() {
            self.board.dirty_board_ids.clear();
            self.board.dirty_board_epochs.clear();
            self.board.pending_item_bases.clear();
            return true;
        }

        let store_epoch = self.board.autosave_store_epoch;
        let meta_generation = self.board.meta_generation;
        let active_view_is_board = self.active_view == ActiveView::Board;
        let active_board_id = self.board.active_board_id.clone();
        let known_active_refs: HashSet<String> =
            if active_view_is_board && let Some(active_id) = active_board_id.as_deref() {
                let mut refs: HashSet<String> = self
                    .board
                    .boards
                    .iter()
                    .find(|b| b.id == active_id)
                    .into_iter()
                    .flat_map(|b| b.items.iter().map(|i| i.item_id.clone()))
                    .filter(|r| self.board.item_meta_cache.contains_key(r))
                    .collect();
                if self.board.hydrated_generation == meta_generation {
                    for (_, cached_refs) in &self.board.cached_boards_lru {
                        refs.extend(cached_refs.iter().cloned());
                    }
                }
                refs
            } else {
                HashSet::new()
            };
        let live_library = if active_view_is_board {
            self.live_library.clone()
        } else {
            None
        };
        let known_paths: HashMap<ItemId, PathBuf> = if live_library.is_some() {
            self.item_media_paths
                .iter()
                .map(|(&id, (p, _))| (id, p.clone()))
                .collect()
        } else {
            HashMap::new()
        };
        let current_meta_gen = Arc::clone(&self.board_meta_generation);
        let saved_boards: Vec<(String, u64, Option<Vec<BoardItem>>)> = snapshots
            .iter()
            .map(|s| {
                (
                    s.id.clone(),
                    s.epoch,
                    s.pending_item_base.as_ref().map(|_| s.items.clone()),
                )
            })
            .collect();

        let slot: JobSlot<BoardAutosaveOutcome> = Arc::new(Mutex::new(None));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let job = BoardAutosaveJob {
            slot: Arc::clone(&slot),
            done: Arc::clone(&done),
        };
        self.board.autosave_job = Some(job);
        #[cfg(test)]
        {
            self.board.autosave_dispatch_count += 1;
        }
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-board-autosave".into())
            .spawn(move || {
                struct DoneSignal(Arc<(Mutex<bool>, Condvar)>);
                impl Drop for DoneSignal {
                    fn drop(&mut self) {
                        let (lock, cvar) = &*self.0;
                        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *finished = true;
                        cvar.notify_all();
                    }
                }
                let _signal = DoneSignal(done);

                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let merged = Self::run_boards_save_snapshots(&dir, &snapshots)
                        .map_err(|e| e.to_string())?;
                    // If a concurrent remote merge introduced unknown `item_id` references on the
                    // active board, resolve ONLY those missing references here off the UI thread.
                    let mut delta_queried_refs = Vec::new();
                    let mut delta_hydrated = HashMap::new();
                    if let (Some(lib), Some(active_id)) = (&live_library, &active_board_id)
                        && current_meta_gen.load(Ordering::SeqCst) == meta_generation
                        && let Some(active) = merged.iter().find(|b| b.id == *active_id)
                    {
                        let mut seen = HashSet::new();
                        for it in &active.items {
                            if !it.is_sticky_note()
                                && !known_active_refs.contains(&it.item_id)
                                && seen.insert(it.item_id.clone())
                            {
                                delta_queried_refs.push(it.item_id.clone());
                            }
                        }
                        if !delta_queried_refs.is_empty() {
                            delta_hydrated = lib.lookup_board_items_batch_with_cache(
                                &delta_queried_refs,
                                |id| known_paths.get(&id).cloned(),
                                || current_meta_gen.load(Ordering::SeqCst) != meta_generation,
                            );
                        }
                    }
                    Ok(BoardAutosavePayload {
                        merged,
                        delta_queried_refs,
                        delta_hydrated,
                    })
                }))
                .unwrap_or_else(|_| {
                    Err("Moodboard autosave worker stopped unexpectedly.".to_string())
                });

                let outcome = BoardAutosaveOutcome {
                    store_epoch,
                    meta_generation,
                    active_board_id,
                    saved_boards,
                    result,
                };
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(outcome);
                }
                drop(_signal);
                if let Some(wake) = waker {
                    wake();
                }
            });

        if spawned.is_err() {
            // OS refused thread creation: fall back to a synchronous flush so edits are never lost.
            self.board.autosave_job = None;
            self.board.dirty_since_s = Some(since);
            return self.flush_dirty_boards_save();
        }
        true
    }

    /// Opens an existing moodboard in Canvas Mode (`ActiveView::Board`).
    pub fn open_board(&mut self, board_id: &str) {
        if !self.board.boards.iter().any(|b| b.id == board_id) {
            return;
        }
        self.flush_dirty_boards_save();
        self.push_nav_history();
        self.reset_folder_unlock_prompt();
        self.viewer_open = false;
        self.tags_browser_open = false;
        self.trash_view = false;
        self.untagged_only = false;
        self.unsorted_only = false;
        self.active_folder = None;
        self.active_smart_folder = None;
        self.active_tag_group = None;
        self.active_view = ActiveView::Board;
        self.board.active_board_id = Some(board_id.to_string());
        self.cancel_board_crop();
        self.board.clear_selection();
        self.board.close_popovers();
        self.board.drag = None;
        self.board.space_panning = false;
        self.ensure_active_board_cache();
        self.refresh_subfolder_bar();
    }

    /// Creates a new moodboard (optionally seeded with `item_ids`), opens it, and persists it
    /// via per-board cross-process locked upsert.
    pub fn create_board(&mut self, name: Option<String>, item_ids: &[ItemId]) -> Option<String> {
        if self.reject_if_read_only("create moodboards") {
            return None;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot save moodboards while boards.json could not be read".to_string());
            return None;
        }
        if self.board.boards.len() >= MAX_BOARDS {
            self.status_toast = Some(format!("Moodboard limit ({MAX_BOARDS}) reached"));
            return None;
        }
        if !self.flush_dirty_boards_save() {
            return None;
        }
        let now = now_epoch_ms();
        let id = fresh_id("board");
        let label = name
            .map(|n| {
                n.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(phoenix_core::board::MAX_BOARD_NAME_CHARS)
                    .collect::<String>()
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("Board {}", self.board.boards.len() + 1));

        let mut board = Moodboard::new(id.clone(), label.clone(), now);
        let items = self.build_board_items_for_selection(item_ids, 1);
        let added_count = items.len();
        board.items = items;
        if !board.items.is_empty() {
            auto_arrange_grid(&mut board.items, DEFAULT_ITEM_HEIGHT, DEFAULT_GRID_GAP);
            let (w, h) = self.board_viewport_size();
            let (vx, vy, zoom) = fit_all_viewport(&board.items, w, h, FIT_PADDING_PT);
            board.viewport_x = vx;
            board.viewport_y = vy;
            board.viewport_zoom = zoom;
        }

        if let Some(dir) = self.boards_data_dir() {
            match upsert_board(&dir, board) {
                Ok(merged) => self.board.boards = merged,
                Err(err) => {
                    self.status_toast = Some(format!("Could not save moodboard: {err}"));
                    return None;
                }
            }
        } else {
            self.board.boards.push(board);
        }

        self.board.bump_structural_revision();
        self.refresh_board_visible_counts();
        self.open_board(&id);
        self.status_toast = Some(if added_count == 0 {
            format!("Created moodboard “{label}”")
        } else {
            format!("Created “{label}” with {added_count} item(s)")
        });
        Some(id)
    }

    /// Adds `item_ids` to an existing moodboard and persists via per-board atomic upsert.
    pub fn add_items_to_board(&mut self, board_id: &str, item_ids: &[ItemId]) -> usize {
        if item_ids.is_empty() || self.reject_if_read_only("edit moodboards") {
            return 0;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot save moodboards while boards.json could not be read".to_string());
            return 0;
        }
        if !self.flush_dirty_boards_save() {
            return 0;
        }
        let Some(board_idx) = self.board.boards.iter().position(|b| b.id == board_id) else {
            return 0;
        };
        let existing_len = self.board.boards[board_idx].items.len();
        let capacity = MAX_ITEMS_PER_BOARD.saturating_sub(existing_len);
        if capacity == 0 {
            self.status_toast = Some(format!("Board is full (max {MAX_ITEMS_PER_BOARD} items)"));
            return 0;
        }
        let mut updated_board = self.board.boards[board_idx].clone();
        let before_items = updated_board.items.clone();
        normalize_z_order(&mut updated_board.items);
        let start_z = (updated_board.items.len() + 1) as i32;
        let to_add = &item_ids[..item_ids.len().min(capacity)];
        let mut new_items = self.build_board_items_for_selection(to_add, start_z);
        if new_items.is_empty() {
            return 0;
        }
        auto_arrange_grid(&mut new_items, DEFAULT_ITEM_HEIGHT, DEFAULT_GRID_GAP);
        // Offset newly added cluster to the right of existing visible items so nothing stacks
        // blindly and locked items do not leak their positions. Use a local lightweight lock
        // check for closed boards so `item_meta_cache` is never mutated on closed boards or error
        // paths.
        let locked = self.locked_folder_ids_set();
        let closed_visible_refs: Option<HashSet<String>> = if !locked.is_empty()
            && self.board.hydrated_board_id.as_deref() != Some(board_id)
            && let Some(lib) = &self.live_library
        {
            let existing_refs: Vec<String> = updated_board
                .items
                .iter()
                .filter(|it| !it.is_sticky_note())
                .map(|it| it.item_id.clone())
                .collect();
            Some(lib.visible_board_item_refs(&existing_refs, &locked))
        } else {
            None
        };
        let visible_existing: Vec<&BoardItem> = updated_board
            .items
            .iter()
            .filter(|it| {
                it.is_sticky_note()
                    || match &closed_visible_refs {
                        Some(vis) => vis.contains(&it.item_id),
                        None => !self.board_item_is_locked(it, &locked),
                    }
            })
            .collect();
        let base_x = visible_existing
            .iter()
            .map(|i| i.x + i.width)
            .fold(None::<f32>, |acc, right| {
                Some(acc.map_or(right, |a| a.max(right)))
            })
            .map_or(0.0, |right| right + DEFAULT_GRID_GAP);
        let base_y = visible_existing
            .iter()
            .map(|i| i.y)
            .fold(None::<f32>, |acc, top| {
                Some(acc.map_or(top, |a| a.min(top)))
            })
            .unwrap_or(0.0);
        for (idx, item) in new_items.iter_mut().enumerate() {
            item.x = (item.x + base_x).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
            item.y = (item.y + base_y).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
            item.z_index = start_z + idx as i32;
        }
        let added = new_items.len();
        let board_name = updated_board.name.clone();
        updated_board.items.extend(new_items);
        normalize_z_order(&mut updated_board.items);
        updated_board.updated_at_ms = now_epoch_ms();

        if let Some(dir) = self.boards_data_dir() {
            match mutate_boards(&dir, |boards| {
                let current = boards
                    .iter_mut()
                    .find(|b| {
                        b.id == board_id
                            && b.created_at_ms == updated_board.created_at_ms
                            && b.items == before_items
                    })
                    .ok_or_else(|| {
                        PhoenixError::InvalidInput("moodboard changed elsewhere".into())
                    })?;
                current.items = updated_board.items;
                current.updated_at_ms = updated_board
                    .updated_at_ms
                    .max(current.updated_at_ms.saturating_add(1));
                Ok(boards.clone())
            }) {
                Ok(merged) => self.board.boards = merged,
                Err(err) => {
                    self.status_toast = Some(format!("Could not save moodboard: {err}"));
                    return 0;
                }
            }
        } else {
            self.board.boards[board_idx] = updated_board;
        }
        self.board.bump_structural_revision();
        self.refresh_board_visible_counts();
        if self.active_view == ActiveView::Board
            && self.board.active_board_id.as_deref() == Some(board_id)
        {
            self.ensure_active_board_cache();
        }
        let after_items = self
            .board
            .boards
            .iter()
            .find(|b| b.id == board_id)
            .unwrap()
            .items
            .clone();
        self.record_board_items_undo(
            "Add to board",
            board_id.to_owned(),
            before_items,
            after_items,
        );
        self.board.pending_item_bases.remove(board_id);
        self.status_toast = Some(format!("Added {added} item(s) to “{board_name}”"));
        added
    }

    /// A phone can change the board while the desktop dialog is open. Patch the latest
    /// name under the boards lock, or require the exact board shown before deleting it.
    fn apply_board_edit(&mut self, board_id: &str, edit: BoardEdit<'_>) -> bool {
        self.wait_for_in_flight_board_autosave();
        let Some(idx) = self.board.boards.iter().position(|b| b.id == board_id) else {
            return false;
        };
        let Some(dir) = self.boards_data_dir() else {
            match edit {
                BoardEdit::Rename(name) => {
                    self.board.boards[idx].name = name.into();
                    self.board.boards[idx].updated_at_ms = now_epoch_ms();
                }
                BoardEdit::Delete => {
                    self.board.boards.remove(idx);
                    self.board.bump_structural_revision();
                }
            }
            return true;
        };
        let expected = &self.board.boards[idx];
        let mut stale = false;
        let result = mutate_boards(&dir, |boards| {
            let current = boards.iter().position(|board| board.id == expected.id);
            match (current, edit) {
                (Some(i), BoardEdit::Rename(name))
                    if boards[i].created_at_ms == expected.created_at_ms
                        && boards[i].name == expected.name =>
                {
                    boards[i].name = name.into();
                    boards[i].updated_at_ms =
                        now_epoch_ms().max(boards[i].updated_at_ms.saturating_add(1));
                }
                (Some(i), BoardEdit::Delete) if boards[i] == *expected => {
                    boards.remove(i);
                }
                _ => {
                    stale = true;
                    return Err(PhoenixError::InvalidInput("moodboard changed".into()));
                }
            }
            Ok(boards.clone())
        });
        match result {
            Ok(boards) => {
                self.board.boards = boards;
                self.board.bump_structural_revision();
                true
            }
            Err(_) if stale => {
                self.close_dialog();
                self.load_boards_from_library();
                if !self.board.load_failed {
                    self.status_toast = Some(
                        "This moodboard changed elsewhere. Review the latest version and try again.".into(),
                    );
                }
                false
            }
            Err(err) => {
                self.status_toast = Some(format!("Could not save moodboards: {err}"));
                false
            }
        }
    }

    /// Renames an existing moodboard without writing back a stale copy of its layout.
    /// Returns `false` (keeping the dialog open) when the name is blank, read-only mode is on,
    /// or saving fails.
    pub fn rename_board(&mut self, board_id: &str, new_name: &str) -> bool {
        if self.reject_if_read_only("rename moodboards") {
            return false;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot rename moodboards while boards.json could not be read".to_string());
            return false;
        }
        let sanitized: String = new_name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(phoenix_core::board::MAX_BOARD_NAME_CHARS)
            .collect();
        if sanitized.is_empty() {
            self.status_toast = Some("A moodboard needs a name".to_string());
            return false;
        }
        let Some(idx) = self.board.boards.iter().position(|b| b.id == board_id) else {
            return true;
        };
        if self.board.boards[idx].name == sanitized {
            return true;
        }
        let old_name = self.board.boards[idx].name.clone();
        if !self.apply_board_edit(board_id, BoardEdit::Rename(&sanitized)) {
            return false;
        }
        self.invalidate_board_item_cache();
        self.status_toast = Some(format!("Renamed moodboard “{old_name}” to “{sanitized}”"));
        true
    }

    /// Returns an error toast and `false` if creating a new moodboard is currently blocked
    /// (read-only mode, unreadable `boards.json`, or board limit reached).
    pub(crate) fn can_create_board(&mut self) -> bool {
        if self.reject_if_read_only("create moodboards") {
            return false;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot save moodboards while boards.json could not be read".to_string());
            return false;
        }
        if self.board.boards.len() >= MAX_BOARDS {
            self.status_toast = Some(format!("Moodboard limit ({MAX_BOARDS}) reached"));
            return false;
        }
        true
    }

    /// Deletes a moodboard by id (never deletes library items) using cross-process locked delete.
    pub fn delete_board(&mut self, board_id: &str) -> bool {
        if self.reject_if_read_only("delete moodboards") {
            return false;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot delete moodboards while boards.json could not be read".to_string());
            return false;
        }
        let Some(idx) = self.board.boards.iter().position(|b| b.id == board_id) else {
            return false;
        };
        let removed_name = self.board.boards[idx].name.clone();
        if !self.apply_board_edit(board_id, BoardEdit::Delete) {
            return false;
        }

        if self.board.active_board_id.as_deref() == Some(board_id) {
            self.cancel_board_crop();
            self.board.clear_selection();
            self.board.close_popovers();
            self.board.drag = None;
            if let Some(next) = self.board.boards.first().map(|b| b.id.clone()) {
                self.board.active_board_id = Some(next);
            } else {
                self.board.active_board_id = None;
                self.purge_board_item_cache();
                if self.active_view == ActiveView::Board {
                    self.active_view = ActiveView::AllItems;
                }
            }
        }
        self.invalidate_board_item_cache();
        self.status_toast = Some(format!("Deleted moodboard “{removed_name}”"));
        true
    }

    /// Removes all selected unlocked placements from the active moodboard (keeps library items intact).
    pub fn remove_selected_board_item(&mut self) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        self.cancel_board_crop();
        let selected_ids = self.unlocked_selected_board_item_ids();
        if selected_ids.is_empty() {
            return false;
        }
        let sel_set: HashSet<String> = selected_ids.into_iter().collect();
        let (board_id, before_items, after_items, removed) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let before_len = board.items.len();
            board.items.retain(|it| !sel_set.contains(&it.id));
            let removed = before_len.saturating_sub(board.items.len());
            if removed == 0 {
                return false;
            }
            (board.id.clone(), before_items, board.items.clone(), removed)
        };
        self.board.bump_structural_revision();
        self.board.clear_selection();
        self.board.close_popovers();
        self.refresh_board_visible_counts();
        self.record_board_items_undo(
            if removed == 1 {
                "Remove from board".to_string()
            } else {
                format!("Remove {removed} cards from board")
            },
            board_id,
            before_items,
            after_items,
        );
        self.mark_boards_dirty();
        self.status_toast = Some(if removed == 1 {
            "Removed from board (library item kept)".to_string()
        } else {
            format!("Removed {removed} items from board (library items kept)")
        });
        true
    }

    pub fn toggle_selected_board_item_flip_h(&mut self) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        self.cancel_board_crop();
        let selected_ids = self.unlocked_selected_board_item_ids();
        if selected_ids.is_empty() {
            return false;
        }
        let sel_set: HashSet<String> = selected_ids.into_iter().collect();
        let (board_id, before_items, after_items, target) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let all_flipped = board
                .items
                .iter()
                .filter(|it| sel_set.contains(&it.id))
                .all(|it| it.flip_h);
            let target = !all_flipped;
            let mut changed = false;
            for item in board.items.iter_mut() {
                if sel_set.contains(&item.id) {
                    item.flip_h = target;
                    changed = true;
                }
            }
            if !changed {
                return false;
            }
            (board.id.clone(), before_items, board.items.clone(), target)
        };
        self.record_board_items_undo("Flip horizontal", board_id, before_items, after_items);
        self.mark_boards_dirty();
        self.status_toast = Some(if target {
            "Flipped horizontally".to_string()
        } else {
            "Horizontal flip cleared".to_string()
        });
        true
    }

    pub fn toggle_selected_board_item_grayscale(&mut self) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        self.cancel_board_crop();
        let selected_ids = self.unlocked_selected_board_item_ids();
        if selected_ids.is_empty() {
            return false;
        }
        let sel_set: HashSet<String> = selected_ids.into_iter().collect();
        let (board_id, before_items, after_items, target) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let all_gray = board
                .items
                .iter()
                .filter(|it| sel_set.contains(&it.id))
                .all(|it| it.grayscale);
            let target = !all_gray;
            let mut changed = false;
            for item in board.items.iter_mut() {
                if sel_set.contains(&item.id) {
                    item.grayscale = target;
                    changed = true;
                }
            }
            if !changed {
                return false;
            }
            (board.id.clone(), before_items, board.items.clone(), target)
        };
        self.record_board_items_undo("Toggle grayscale", board_id, before_items, after_items);
        self.mark_boards_dirty();
        self.status_toast = Some(if target {
            "Grayscale on".to_string()
        } else {
            "Grayscale off".to_string()
        });
        true
    }

    pub fn rotate_selected_board_item(&mut self, delta_deg: f32) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        self.cancel_board_crop();
        let selected_ids = self.unlocked_selected_board_item_ids();
        if selected_ids.is_empty() {
            return false;
        }
        let sel_set: HashSet<String> = selected_ids.into_iter().collect();
        let (board_id, before_items, after_items, count) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let mut count = 0usize;
            for item in board.items.iter_mut() {
                if sel_set.contains(&item.id) {
                    item.rotation_deg = (item.rotation_deg + delta_deg).rem_euclid(360.0);
                    count += 1;
                }
            }
            if count == 0 {
                return false;
            }
            (board.id.clone(), before_items, board.items.clone(), count)
        };
        self.record_board_items_undo(
            if count == 1 {
                "Rotate card"
            } else {
                "Rotate cards"
            },
            board_id,
            before_items,
            after_items,
        );
        self.mark_boards_dirty();
        true
    }

    /// Sets opacity for all currently selected unlocked placements on the active board, clamped to
    /// [`MIN_UI_OPACITY`]`..=1.0`, recording a single undo step and scheduling autosave.
    pub fn set_selected_board_items_opacity(&mut self, opacity: f32) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        self.cancel_board_crop();
        if !opacity.is_finite() {
            return false;
        }
        let clamped = ((opacity.clamp(MIN_UI_OPACITY, 1.0) * 100.0).round() / 100.0)
            .clamp(MIN_UI_OPACITY, 1.0);
        let selected_ids = self.unlocked_selected_board_item_ids();
        if selected_ids.is_empty() {
            return false;
        }
        let sel_set: HashSet<String> = selected_ids.into_iter().collect();
        let (board_id, before_items, after_items, count) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let mut changed = 0usize;
            for item in board.items.iter_mut() {
                if sel_set.contains(&item.id) && (item.opacity - clamped).abs() >= 1e-4 {
                    item.opacity = clamped;
                    changed += 1;
                }
            }
            if changed == 0 {
                return false;
            }
            (board.id.clone(), before_items, board.items.clone(), changed)
        };
        self.record_board_items_undo(
            if count == 1 {
                "Change card opacity"
            } else {
                "Change cards opacity"
            },
            board_id,
            before_items,
            after_items,
        );
        self.mark_boards_dirty();
        self.status_toast = Some(format!("Opacity {}%", (clamped * 100.0).round() as u32));
        true
    }

    /// Steps opacity of each currently selected unlocked placement independently by `delta`
    /// (e.g. `±0.10`), preserving relative opacity differences across mixed selections and
    /// clamping each card to [`MIN_UI_OPACITY`]`..=1.0`.
    pub fn step_selected_board_items_opacity(&mut self, delta: f32) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        self.cancel_board_crop();
        if !delta.is_finite() {
            return false;
        }
        let selected_ids = self.unlocked_selected_board_item_ids();
        if selected_ids.is_empty() {
            return false;
        }
        let sel_set: HashSet<String> = selected_ids.into_iter().collect();
        let (board_id, before_items, after_items, changed, single_pct) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let mut changed = 0usize;
            let mut first_pct: Option<u32> = None;
            let mut all_same = true;
            for item in board.items.iter_mut() {
                if sel_set.contains(&item.id) {
                    let next = (((item.opacity + delta).clamp(MIN_UI_OPACITY, 1.0) * 100.0)
                        .round()
                        / 100.0)
                        .clamp(MIN_UI_OPACITY, 1.0);
                    if (item.opacity - next).abs() >= 1e-4 {
                        item.opacity = next;
                        changed += 1;
                    }
                    let pct = (item.opacity * 100.0).round() as u32;
                    match first_pct {
                        None => first_pct = Some(pct),
                        Some(prev) if prev != pct => all_same = false,
                        _ => {}
                    }
                }
            }
            if changed == 0 {
                return false;
            }
            (
                board.id.clone(),
                before_items,
                board.items.clone(),
                changed,
                if all_same { first_pct } else { None },
            )
        };
        self.record_board_items_undo(
            if changed == 1 {
                "Change card opacity"
            } else {
                "Change cards opacity"
            },
            board_id,
            before_items,
            after_items,
        );
        self.mark_boards_dirty();
        self.status_toast = Some(match single_pct {
            Some(pct) => format!("Opacity {pct}%"),
            None => format!("Adjusted opacity for {changed} cards"),
        });
        true
    }

    /// Opens the note editor modal to create a new standalone sticky note on the active board
    /// (placed near viewport center when `world_pos` is `None`).
    pub fn open_create_board_note(&mut self, world_pos: Option<(f32, f32)>) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot edit moodboards while boards.json could not be read".to_string());
            return false;
        }
        let Some(item_count) = self.active_board().map(|b| b.items.len()) else {
            return false;
        };
        if item_count >= MAX_ITEMS_PER_BOARD {
            self.status_toast = Some(format!("Board is full (max {MAX_ITEMS_PER_BOARD} items)"));
            return false;
        }
        self.cancel_board_crop();
        self.board.close_popovers();
        self.board.dialog_note_target = Some(BoardNoteDialogTarget::New { world_pos });
        self.open_dialog(crate::dialogs::Dialog::EditBoardNote);
        true
    }

    /// Opens the note editor modal for an existing unlocked sticky note or image card placement.
    pub fn open_edit_board_note(&mut self, placement_id: &str) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot edit moodboards while boards.json could not be read".to_string());
            return false;
        }
        let locked = self.locked_folder_ids_set();
        let Some(board_id) = self.active_board().and_then(|board| {
            let item = board.items.iter().find(|it| it.id == placement_id)?;
            if self.board_item_is_locked(item, &locked) {
                return None;
            }
            Some(board.id.clone())
        }) else {
            return false;
        };
        self.cancel_board_crop();
        self.board.close_popovers();
        self.board.dialog_note_target = Some(BoardNoteDialogTarget::Existing {
            board_id,
            placement_id: placement_id.to_string(),
        });
        self.open_dialog(crate::dialogs::Dialog::EditBoardNote);
        true
    }

    /// Adds a standalone sticky note (`item_id == BOARD_NOTE_ITEM_ID`) to the active moodboard
    /// near the viewport center (or at `world_pos`), selects it, records undo, and marks dirty.
    pub fn add_sticky_note_to_active_board(
        &mut self,
        note_text: &str,
        world_pos: Option<(f32, f32)>,
    ) -> Option<String> {
        if self.reject_if_read_only("edit moodboards") {
            return None;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot edit moodboards while boards.json could not be read".to_string());
            return None;
        }
        let clean = sanitize_board_note(note_text)?;
        let (canvas_w, canvas_h) = self.board_viewport_size();
        let (board_id, placement_id, before_items, after_items) = {
            let board = self.active_board_mut()?;
            if board.items.len() >= MAX_ITEMS_PER_BOARD {
                self.status_toast =
                    Some(format!("Board is full (max {MAX_ITEMS_PER_BOARD} items)"));
                return None;
            }
            let before_items = board.items.clone();
            let sticky_count = board.items.iter().filter(|it| it.is_sticky_note()).count();
            let (x, y) = match world_pos {
                Some((wx, wy)) => (
                    wx.clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
                    wy.clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
                ),
                None => {
                    let (cx, cy) = screen_to_world(
                        canvas_w * 0.5,
                        canvas_h * 0.5,
                        board.viewport_x,
                        board.viewport_y,
                        board.viewport_zoom,
                    );
                    let stagger = (sticky_count % 5) as f32 * 24.0;
                    (
                        (cx - DEFAULT_NOTE_WIDTH * 0.5 + stagger)
                            .clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
                        (cy - DEFAULT_NOTE_HEIGHT * 0.5 + stagger)
                            .clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
                    )
                }
            };
            let placement_id = fresh_id("bi");
            let z_index = board.max_z_index().saturating_add(1);
            board.items.push(BoardItem {
                id: placement_id.clone(),
                item_id: BOARD_NOTE_ITEM_ID.to_string(),
                x,
                y,
                width: DEFAULT_NOTE_WIDTH,
                height: DEFAULT_NOTE_HEIGHT,
                z_index,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: Some(clean),
                crop: None,
            });
            normalize_z_order(&mut board.items);
            (
                board.id.clone(),
                placement_id,
                before_items,
                board.items.clone(),
            )
        };
        self.board.bump_structural_revision();
        self.board.select_single(placement_id.clone());
        self.refresh_board_visible_counts();
        self.record_board_items_undo("Add sticky note", board_id, before_items, after_items);
        self.mark_boards_dirty();
        self.status_toast = Some("Added sticky note".to_string());
        Some(placement_id)
    }

    /// Updates the note text on an unlocked sticky note or image card placement.
    /// Clearing text on a standalone sticky note removes the sticky note; clearing text on an
    /// image card removes only its caption while keeping the card.
    pub fn set_board_item_note(
        &mut self,
        board_id: &str,
        placement_id: &str,
        note_text: &str,
    ) -> bool {
        if self.reject_if_read_only("edit moodboards") {
            return false;
        }
        if self.board.load_failed {
            self.status_toast =
                Some("Cannot edit moodboards while boards.json could not be read".to_string());
            return false;
        }
        let locked = self.locked_folder_ids_set();
        let Some(board_idx) = self.board.boards.iter().position(|b| b.id == board_id) else {
            self.status_toast =
                Some("That moodboard was removed before your note could be saved.".to_string());
            return false;
        };
        let Some(item) = self.board.boards[board_idx]
            .items
            .iter()
            .find(|it| it.id == placement_id)
        else {
            self.status_toast = Some(
                "That card was removed from the moodboard before your note could be saved."
                    .to_string(),
            );
            return false;
        };
        if self.board_item_is_locked(item, &locked) {
            self.status_toast = Some("Unlock this card before editing its note.".to_string());
            return false;
        }
        let is_sticky = item.is_sticky_note();
        let clean = sanitize_board_note(note_text);
        let (before_items, after_items, label, toast, removed_sticky) = {
            let board = &mut self.board.boards[board_idx];
            let before_items = board.items.clone();
            let Some(pos) = board.items.iter().position(|it| it.id == placement_id) else {
                return false;
            };
            if is_sticky && clean.is_none() {
                board.items.remove(pos);
                (
                    before_items,
                    board.items.clone(),
                    "Remove sticky note",
                    "Removed sticky note",
                    true,
                )
            } else if board.items[pos].note == clean {
                return true;
            } else {
                let cleared = clean.is_none();
                board.items[pos].note = clean;
                let (label, toast) = if is_sticky {
                    ("Edit sticky note", "Updated sticky note")
                } else if cleared {
                    ("Clear card caption", "Cleared card caption")
                } else {
                    ("Edit card caption", "Updated card caption")
                };
                (before_items, board.items.clone(), label, toast, false)
            }
        };
        if removed_sticky {
            self.board.bump_structural_revision();
            self.board.selected_item_ids.remove(placement_id);
            if self.board.selection_anchor_id.as_deref() == Some(placement_id) {
                self.board.selection_anchor_id =
                    self.board.selected_item_ids.iter().next().cloned();
            }
            self.refresh_board_visible_counts();
        }
        self.record_board_items_undo(label, board_id.to_string(), before_items, after_items);
        self.mark_boards_dirty();
        self.status_toast = Some(toast.to_string());
        true
    }

    fn build_board_export_snapshot(&self, board_id: &str) -> Option<BoardExportSnapshot> {
        if self.is_locked() {
            return None;
        }
        let board = self.board.boards.iter().find(|b| b.id == board_id)?;
        let locked = self.locked_folder_ids_set();
        let cache_fresh_for_board = self.board.hydrated_generation == self.board.meta_generation
            && self.board.hydrated_board_id.as_deref() == Some(board_id);
        let mut items = Vec::new();
        for item in &board.items {
            if item.is_sticky_note() {
                items.push(BoardExportItem {
                    item: item.clone(),
                    media_path: None,
                    label: String::new(),
                    swatch: (254, 243, 199),
                });
                continue;
            }
            let fresh_meta = cache_fresh_for_board
                .then(|| self.board.item_meta_cache.get(&item.item_id))
                .flatten();
            let local_summary = item
                .item_id
                .parse::<u32>()
                .ok()
                .and_then(|num| self.store.get_by_id(ItemId(num)));
            // Exclude cards known to be in locked folders immediately. When a live library is
            // attached and metadata hydration is stale or for another board, pass unresolved
            // cards to the export worker with `media_path: None` — the worker re-checks locks on
            // SQLite (`visible_board_item_refs`, failing closed) and resolves fresh paths.
            if !locked.is_empty() {
                if let Some(meta) = fresh_meta {
                    if meta.folders.iter().any(|f| locked.contains(f)) {
                        continue;
                    }
                } else if let Some(summary) = local_summary {
                    if summary.folders.iter().any(|f| locked.contains(f)) {
                        continue;
                    }
                } else if self.live_library.is_none() {
                    continue;
                }
            }
            let media_path = fresh_meta.and_then(|m| m.media_path.clone()).or_else(|| {
                (cache_fresh_for_board || self.live_library.is_none())
                    .then(|| {
                        local_summary
                            .and_then(|s| self.item_media_paths.get(&s.id).map(|(p, _)| p.clone()))
                    })
                    .flatten()
            });
            let label = fresh_meta
                .map(|m| m.name.clone())
                .or_else(|| local_summary.map(|s| s.name.clone()))
                .unwrap_or_else(|| item.item_id.clone());
            let swatch = fresh_meta
                .and_then(|m| m.swatch)
                .or_else(|| local_summary.and_then(|s| s.palettes.first().map(|p| (p.r, p.g, p.b))))
                .unwrap_or((64, 72, 88));
            items.push(BoardExportItem {
                item: item.clone(),
                media_path,
                label,
                swatch,
            });
        }
        if items.is_empty() {
            return None;
        }
        let mut forbidden_roots = Vec::new();
        if let Some(lib) = &self.live_library {
            forbidden_roots.push(lib.uploads_dir());
            if let Some(root) = &lib.library_root {
                forbidden_roots.push(root.clone());
            }
        }
        Some(BoardExportSnapshot {
            background_hex: board.background_hex.clone(),
            dark_theme: self.prefs.dark,
            items,
            live_library: self.live_library.clone(),
            locked_folders: locked,
            forbidden_roots,
        })
    }

    /// Cancels any running offscreen moodboard export job silently (called on app lock, folder
    /// relock, library switch, and board store reset) and bumps `export_epoch` so late completions
    /// never surface a toast.
    pub fn cancel_board_export(&mut self) {
        self.board.export_epoch = self.board.export_epoch.wrapping_add(1);
        self.board.painted_export_progress = 0;
        if let Some(job) = self.board.export_job.take() {
            job.progress.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// User-initiated cancellation of the running moodboard export (from the global busy chip or
    /// export popover). Keeps the job visible in the "Stopping…" state until the worker exits
    /// cooperatively and removes any `.part` file, then shows a brief confirmation toast.
    pub fn request_cancel_board_export(&mut self) {
        if let Some(job) = &self.board.export_job {
            job.progress.request_user_cancel();
        }
    }

    /// Prompts for a destination with `tx.save_file` (falling back to `default_export_dir()`)
    /// and exports the originating moodboard as PNG or single-page PDF off the UI thread. Captures
    /// the originating `board_id` so switching boards while the save dialog is open still exports
    /// the intended board (or aborts cleanly if that board was deleted or the library changed).
    /// Allowed in read-only mode; excludes locked-folder items and rejects forbidden destinations.
    pub fn begin_export_active_board(&mut self, format: BoardExportFormat, tx: &mut Tx) {
        if self.is_locked() || self.board.export_job.is_some() {
            return;
        }
        self.board.close_popovers();
        let Some((origin_board_id, board_name, has_any_items)) = self
            .active_board()
            .map(|b| (b.id.clone(), b.name.clone(), !b.items.is_empty()))
        else {
            return;
        };
        let hydration_pending = self.board.pending_hydration.is_some()
            || self.board.hydrated_generation != self.board.meta_generation;
        if self.visible_board_item_count() == 0 && !(has_any_items && hydration_pending) {
            self.status_toast = Some("Add items to the moodboard before exporting".to_string());
            return;
        }
        let suggested = suggested_board_export_filename(&board_name, format);
        let fallback_dir = self.default_export_dir().or_else(|| {
            self.board
                .data_dir_override
                .as_ref()
                .map(|d| d.join("exports"))
        });
        let origin_library = self.live_library.as_ref().map(Arc::downgrade);
        let origin_store_epoch = self.board.autosave_store_epoch;
        let options = FileDialogOptions {
            title: format.dialog_title().to_string(),
            file_name: Some(suggested.clone()),
            ..FileDialogOptions::default()
        }
        .filter(format.label(), &[format.extension()]);
        tx.save_file(
            options,
            move |s: &mut DesktopState,
                  result: Result<Option<PathBuf>, rune::FileDialogError>,
                  _tx: &mut Tx| {
                if matches!(result, Ok(None)) {
                    return;
                }
                if s.is_locked() {
                    return;
                }
                let same_library = match (&origin_library, &s.live_library) {
                    (Some(old), Some(cur)) => old.ptr_eq(&Arc::downgrade(cur)),
                    (None, None) => true,
                    _ => false,
                };
                if !same_library || s.board.autosave_store_epoch != origin_store_epoch {
                    s.status_toast =
                        Some("Export cancelled. The open library changed.".to_string());
                    return;
                }
                if !s.board.boards.iter().any(|b| b.id == origin_board_id) {
                    s.status_toast =
                        Some("Could not export moodboard: the board was deleted.".to_string());
                    return;
                }
                let (dest, confirmed) = match result {
                    Ok(Some(dest)) => (dest, true),
                    Ok(None) => return,
                    Err(_) => match fallback_dir {
                        Some(dir) => (dir.join(&suggested), false),
                        None => {
                            s.status_toast =
                                Some("Could not open save dialog for moodboard export".to_string());
                            return;
                        }
                    },
                };
                s.export_board_by_id_to_path(&origin_board_id, format, dest, confirmed);
            },
        );
    }

    /// Runs an offscreen PNG or PDF export of the active moodboard to `dest`. Uses a background
    /// worker thread when `self.waker` is present, or runs synchronously in headless tests.
    pub fn export_active_board_to_path(
        &mut self,
        format: BoardExportFormat,
        dest: PathBuf,
        dest_confirmed: bool,
    ) -> bool {
        let Some(board_id) = self.board.active_board_id.clone() else {
            return false;
        };
        self.export_board_by_id_to_path(&board_id, format, dest, dest_confirmed)
    }

    /// Runs an offscreen PNG or PDF export of `board_id` to `dest`. Uses a background worker
    /// thread with cooperative cancellation when `self.waker` is present, or runs synchronously
    /// in headless tests.
    pub fn export_board_by_id_to_path(
        &mut self,
        board_id: &str,
        format: BoardExportFormat,
        dest: PathBuf,
        dest_confirmed: bool,
    ) -> bool {
        if self.is_locked() {
            return false;
        }
        if self.board.export_job.is_some() {
            self.status_toast = Some("A moodboard export is already running".to_string());
            return false;
        }
        let Some(snapshot) = self.build_board_export_snapshot(board_id) else {
            self.status_toast = Some("Add items to the moodboard before exporting".to_string());
            return false;
        };

        let Some(waker) = self.waker.clone() else {
            let result =
                export_board_to_path_cancellable(&snapshot, format, &dest, dest_confirmed, None);
            let ok = result.is_ok();
            self.apply_board_export_outcome(result, false);
            return ok;
        };

        self.board.export_epoch = self.board.export_epoch.wrapping_add(1);
        let export_epoch = self.board.export_epoch;
        let slot: JobSlot<BoardExportOutcome> = Arc::new(Mutex::new(None));
        let progress = BoardExportProgress::new(Some(waker.clone()));
        #[cfg(test)]
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let job = BoardExportJob {
            format,
            slot: Arc::clone(&slot),
            progress: Arc::clone(&progress),
            #[cfg(test)]
            done: Arc::clone(&done),
        };
        self.board.painted_export_progress = 0;
        self.board.export_job = Some(job);

        let worker_snapshot = snapshot.clone();
        let worker_dest = dest.clone();
        let worker_progress = Arc::clone(&progress);
        let spawned = std::thread::Builder::new()
            .name("suzaku-board-export".into())
            .spawn(move || {
                #[cfg(test)]
                struct DoneSignal(Arc<(Mutex<bool>, Condvar)>);
                #[cfg(test)]
                impl Drop for DoneSignal {
                    fn drop(&mut self) {
                        let (lock, cvar) = &*self.0;
                        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *finished = true;
                        cvar.notify_all();
                    }
                }
                #[cfg(test)]
                let _signal = DoneSignal(done);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    export_board_to_path_with_progress(
                        &worker_snapshot,
                        format,
                        &worker_dest,
                        dest_confirmed,
                        Some(&worker_progress.cancel),
                        Some(&worker_progress),
                    )
                }))
                .unwrap_or_else(|_| {
                    Err(BoardExportError::Failed(
                        "Moodboard export worker stopped unexpectedly.".to_string(),
                    ))
                });
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(BoardExportOutcome {
                        export_epoch,
                        result,
                    });
                }
                #[cfg(test)]
                drop(_signal);
                waker();
            });

        if spawned.is_err() {
            self.board.export_job = None;
            let result =
                export_board_to_path_cancellable(&snapshot, format, &dest, dest_confirmed, None);
            let ok = result.is_ok();
            self.apply_board_export_outcome(result, false);
            return ok;
        }
        true
    }

    fn apply_board_export_outcome(
        &mut self,
        result: Result<BoardExportReport, BoardExportError>,
        user_cancelled: bool,
    ) {
        if self.is_locked() {
            return;
        }
        match result {
            Ok(report) => {
                let file_name = report
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|n| !n.is_empty())
                    .unwrap_or("moodboard");
                let msg = format!(
                    "Exported moodboard {} ({} × {}) — {}",
                    report.format.label(),
                    report.size.0,
                    report.size.1,
                    file_name
                );
                self.toast_with_reveal(msg, report.path);
            }
            Err(BoardExportError::Cancelled) => {
                if user_cancelled {
                    self.toast_reveal_path = None;
                    self.status_toast = Some("Export cancelled".to_string());
                }
            }
            Err(BoardExportError::Failed(err)) => {
                self.toast_reveal_path = None;
                self.status_toast = Some(format!("Could not export moodboard: {err}"));
            }
        }
    }

    /// Drains a completed background moodboard PNG / PDF export on the UI thread, ignoring
    /// cancelled or superseded outcomes (e.g. after app lock, folder relock, or library switch).
    /// Also returns `true` whenever live export progress ticked so Rune repaints the busy chip.
    pub fn drain_board_export(&mut self) -> bool {
        let mut progress_changed = false;
        if let Some(job) = &self.board.export_job {
            let version = job.progress.version.load(Ordering::SeqCst);
            if version != self.board.painted_export_progress {
                self.board.painted_export_progress = version;
                progress_changed = true;
            }
        }
        let Some(outcome) = self
            .board
            .export_job
            .as_ref()
            .and_then(|job| job.slot.lock().ok()?.take())
        else {
            return progress_changed;
        };
        let finished_job = self.board.export_job.take();
        self.board.painted_export_progress = 0;
        let user_cancelled = finished_job
            .as_ref()
            .is_some_and(|job| job.progress.user_cancelled.load(Ordering::Acquire));
        if self.is_locked() || outcome.export_epoch != self.board.export_epoch {
            return false;
        }
        self.apply_board_export_outcome(outcome.result, user_cancelled);
        true
    }

    #[cfg(test)]
    pub(crate) fn wait_for_in_flight_board_export(&mut self) {
        if let Some(job) = self.board.export_job.clone() {
            let (lock, cvar) = &*job.done;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                finished = cvar.wait(finished).unwrap_or_else(|e| e.into_inner());
            }
            drop(finished);
            self.drain_board_export();
        }
    }

    pub fn bring_selected_board_items_to_front(&mut self) -> bool {
        self.reorder_selected_cards(true)
    }

    pub fn send_selected_board_item_to_back(&mut self) -> bool {
        self.reorder_selected_cards(false)
    }

    fn reorder_selected_cards(&mut self, front: bool) -> bool {
        if self.reject_if_read_only("reorder moodboard items") {
            return false;
        }
        let selected: HashSet<_> = self
            .unlocked_selected_board_item_ids()
            .into_iter()
            .collect();
        let locked = self.locked_folder_ids_set();
        let Some(board) = self.active_board() else {
            return false;
        };
        if selected.is_empty() {
            return false;
        }
        let mut order: Vec<_> = board
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| !self.board_item_is_locked(it, &locked))
            .map(|(i, it)| (i, it.z_index, selected.contains(&it.id)))
            .collect();
        order.sort_by_key(|&(_, z, on)| (on == front, z));
        let board = self.active_board_mut().unwrap();
        let before = board.items.clone();
        for (rank, (index, _, _)) in order.into_iter().enumerate() {
            board.items[index].z_index = rank as i32 + 1;
        }
        if board.items == before {
            return false;
        }
        let id = board.id.clone();
        let after = board.items.clone();
        self.board.bump_structural_revision();
        self.record_board_items_undo(
            if front {
                "Bring to front"
            } else {
                "Send to back"
            },
            id,
            before,
            after,
        );
        self.mark_boards_dirty();
        true
    }

    /// Computes the board item indices targeted by scoped arrange/align/normalize operations:
    /// selected unlocked cards when 2+ are selected, or all visible unlocked cards otherwise.
    fn arrange_scope_indices(&mut self) -> (Vec<usize>, bool) {
        let locked = self.locked_folder_ids_set();
        let selected_ids = self.unlocked_selected_board_item_ids();
        let Some(board) = self.active_board() else {
            return (Vec::new(), false);
        };
        if selected_ids.len() >= 2 {
            let sel_set: HashSet<String> = selected_ids.into_iter().collect();
            let indices = board
                .items
                .iter()
                .enumerate()
                .filter(|(_, it)| {
                    sel_set.contains(&it.id) && !self.board_item_is_locked(it, &locked)
                })
                .map(|(idx, _)| idx)
                .collect();
            (indices, true)
        } else {
            let indices = board
                .items
                .iter()
                .enumerate()
                .filter(|(_, it)| !self.board_item_is_locked(it, &locked))
                .map(|(idx, _)| idx)
                .collect();
            (indices, false)
        }
    }

    /// Aligns selected unlocked cards (when 2+ are selected) or all visible unlocked cards.
    pub fn align_active_board_items(&mut self, align: BoardAlign) -> bool {
        if self.reject_if_read_only("arrange moodboard") {
            return false;
        }
        self.cancel_board_crop();
        let (indices, _scoped) = self.arrange_scope_indices();
        if indices.len() < 2 {
            return false;
        }
        let (board_id, before_items, after_items) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let mut subset: Vec<BoardItem> = indices
                .iter()
                .map(|&idx| board.items[idx].clone())
                .collect();
            align_board_items(&mut subset, align);
            for (&orig_idx, updated) in indices.iter().zip(subset) {
                board.items[orig_idx] = updated;
            }
            (board.id.clone(), before_items, board.items.clone())
        };
        self.record_board_items_undo(align.label(), board_id, before_items, after_items);
        self.mark_boards_dirty();
        self.status_toast = Some(align.label().to_string());
        true
    }

    /// Normalizes width or height across selected unlocked cards (when 2+ are selected) or all
    /// visible unlocked cards, preserving aspect ratios.
    pub fn normalize_active_board_items(&mut self, mode: BoardNormalize) -> bool {
        if self.reject_if_read_only("arrange moodboard") {
            return false;
        }
        self.cancel_board_crop();
        let (indices, _scoped) = self.arrange_scope_indices();
        if indices.len() < 2 {
            return false;
        }
        let (board_id, before_items, after_items) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let mut subset: Vec<BoardItem> = indices
                .iter()
                .map(|&idx| board.items[idx].clone())
                .collect();
            normalize_board_items(&mut subset, mode);
            for (&orig_idx, updated) in indices.iter().zip(subset) {
                board.items[orig_idx] = updated;
            }
            (board.id.clone(), before_items, board.items.clone())
        };
        self.record_board_items_undo(mode.label(), board_id, before_items, after_items);
        self.mark_boards_dirty();
        self.status_toast = Some(mode.label().to_string());
        true
    }

    pub fn auto_arrange_active_board(&mut self) -> bool {
        if self.reject_if_read_only("arrange moodboard") {
            return false;
        }
        self.cancel_board_crop();
        let (w, h) = self.board_viewport_size();
        let (indices, scoped_selection) = self.arrange_scope_indices();
        if indices.is_empty() {
            return false;
        }
        let (board_id, before_items, after_items, count) = {
            let Some(board) = self.active_board_mut() else {
                return false;
            };
            let before_items = board.items.clone();
            let mut subset: Vec<BoardItem> = indices
                .iter()
                .map(|&idx| board.items[idx].clone())
                .collect();
            let count = subset.len();
            if scoped_selection {
                // Pack ONLY the selected cluster anchored at its current top-left origin so
                // unselected and locked cards stay untouched and the viewport does not jump.
                let origin_x = subset
                    .iter()
                    .map(|it| board_item_world_bounds(it).min_x)
                    .fold(f32::INFINITY, f32::min);
                let origin_y = subset
                    .iter()
                    .map(|it| board_item_world_bounds(it).min_y)
                    .fold(f32::INFINITY, f32::min);
                let avg_h = (subset.iter().map(|it| it.height).sum::<f32>() / count as f32)
                    .clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);
                pack_board_items_grid(&mut subset, origin_x, origin_y, avg_h, DEFAULT_GRID_GAP);
                for (&orig_idx, arranged) in indices.iter().zip(subset) {
                    board.items[orig_idx] = arranged;
                }
            } else {
                // Partition visible vs locked items: arrange and fit ONLY visible items so locked
                // items remain completely untouched and leave no gaps or viewport leaks.
                auto_arrange_grid(&mut subset, DEFAULT_ITEM_HEIGHT, DEFAULT_GRID_GAP);
                for (&orig_idx, arranged) in indices.iter().zip(subset.iter()) {
                    board.items[orig_idx] = arranged.clone();
                }
                let (vx, vy, zoom) = fit_all_viewport(&subset, w, h, FIT_PADDING_PT);
                board.viewport_x = vx;
                board.viewport_y = vy;
                board.viewport_zoom = zoom;
            }
            (board.id.clone(), before_items, board.items.clone(), count)
        };
        let label = if scoped_selection {
            format!("Pack {count} cards")
        } else {
            "Auto-arrange board".to_string()
        };
        self.record_board_items_undo(label, board_id, before_items, after_items);
        self.mark_boards_dirty();
        self.status_toast = Some(if scoped_selection {
            format!("Packed {count} selected items")
        } else {
            "Auto-arranged board grid".to_string()
        });
        true
    }

    pub fn fit_active_board(&mut self) {
        let (w, h) = self.board_viewport_size();
        let locked = self.locked_folder_ids_set();
        let visible: Vec<BoardItem> = self
            .active_board()
            .map(|b| {
                b.items
                    .iter()
                    .filter(|it| !self.board_item_is_locked(it, &locked))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if let Some(board) = self.active_board_mut() {
            let (vx, vy, zoom) = fit_all_viewport(&visible, w, h, FIT_PADDING_PT);
            board.viewport_x = vx;
            board.viewport_y = vy;
            board.viewport_zoom = zoom;
            self.mark_boards_dirty();
        }
    }

    pub fn zoom_active_board_by(&mut self, factor: f32, focus: Option<(f32, f32)>) {
        let (w, h) = self.board_viewport_size();
        let pivot = focus.unwrap_or((w * 0.5, h * 0.5));
        if let Some(board) = self.active_board_mut() {
            let (vx, vy, zoom) = focal_zoom(
                board.viewport_x,
                board.viewport_y,
                board.viewport_zoom,
                factor,
                pivot,
            );
            board.viewport_x = vx;
            board.viewport_y = vy;
            board.viewport_zoom = zoom;
            self.mark_boards_dirty();
        }
    }

    fn board_viewport_size(&self) -> (f32, f32) {
        let w = if self.board.canvas_rect[2] > 32.0 {
            self.board.canvas_rect[2]
        } else {
            960.0
        };
        let h = if self.board.canvas_rect[3] > 32.0 {
            self.board.canvas_rect[3]
        } else {
            640.0
        };
        (w, h)
    }

    fn build_board_items_for_selection(&self, ids: &[ItemId], start_z: i32) -> Vec<BoardItem> {
        let locked = self.locked_folder_ids_set();
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            let summary = self.store.get_by_id(id).cloned();
            let folders = summary
                .as_ref()
                .map(|s| s.folders.clone())
                .unwrap_or_default();
            if !locked.is_empty() && folders.iter().any(|f| locked.contains(f)) {
                continue;
            }
            let eagle_id = self
                .live_library
                .as_ref()
                .and_then(|lib| lib.item_eagle_id(id))
                .unwrap_or_else(|| id.0.to_string());
            if !locked.is_empty()
                && folders.is_empty()
                && let Some(lib) = &self.live_library
                && let Some(found) = lib.lookup_board_item(&eagle_id)
                && found.folders.iter().any(|f| locked.contains(f))
            {
                continue;
            }
            let (nat_w, nat_h) = summary
                .as_ref()
                .map(|s| (s.width, s.height))
                .unwrap_or((320, 240));
            let aspect = if nat_w > 0 && nat_h > 0 {
                (nat_w as f32 / nat_h as f32).clamp(0.2, 5.0)
            } else {
                4.0 / 3.0
            };
            let height = DEFAULT_ITEM_HEIGHT;
            let width = (height * aspect).clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT);

            let z_index = start_z + out.len() as i32;
            out.push(BoardItem {
                id: fresh_id("bi"),
                item_id: eagle_id,
                x: 0.0,
                y: 0.0,
                width,
                height,
                z_index,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            });
        }
        out
    }

    /// Primes metadata & folder memberships for every item across ALL loaded moodboards in a
    /// single batched SQLite lookup.
    #[cfg(test)]
    pub fn prime_all_boards_cache(&mut self) {
        let missing_refs: Vec<String> = self
            .board
            .boards
            .iter()
            .flat_map(|b| b.items.iter().map(|i| i.item_id.clone()))
            .filter(|r| !self.board.item_meta_cache.contains_key(r))
            .collect();
        self.hydrate_board_item_refs(missing_refs);
    }

    fn hydrate_board_item_refs(&mut self, missing_refs: Vec<String>) {
        if missing_refs.is_empty() {
            return;
        }

        let batch = if let Some(lib) = self.live_library.clone() {
            #[cfg(test)]
            {
                self.board.meta_query_count += 1;
            }
            let item_media_paths = &self.item_media_paths;
            lib.lookup_board_items_batch_with_cache(
                &missing_refs,
                |id| item_media_paths.get(&id).map(|(p, _)| p.clone()),
                || false,
            )
        } else {
            HashMap::new()
        };

        self.apply_board_lookups_to_cache(batch, &missing_refs);
    }

    /// Inserts resolved lookups into `board.item_meta_cache`, skipping any item belonging to a
    /// currently locked folder so locked item metadata is never retained in memory.
    fn apply_board_lookups_to_cache(
        &mut self,
        batch: HashMap<String, BoardItemLookup>,
        queried_refs: &[String],
    ) {
        self.board.bump_structural_revision();
        let locked = self.locked_folder_ids_set();
        let mut skipped_locked: HashSet<String> = HashSet::new();
        for (item_ref, found) in batch {
            if !locked.is_empty() && found.folders.iter().any(|f| locked.contains(f)) {
                skipped_locked.insert(item_ref);
                continue;
            }
            let swatch = self
                .store
                .get_by_id(found.id)
                .and_then(|s| s.palettes.first().map(|p| (p.r, p.g, p.b)));
            self.board.item_meta_cache.insert(
                item_ref,
                ResolvedBoardItem {
                    local_id: Some(found.id),
                    name: found.name,
                    ext: found.ext,
                    natural_w: found.width,
                    natural_h: found.height,
                    folders: found.folders,
                    media_path: found.path,
                    swatch,
                },
            );
        }

        for item_ref in queried_refs {
            if self.board.item_meta_cache.contains_key(item_ref)
                || skipped_locked.contains(item_ref)
            {
                continue;
            }
            if let Ok(num) = item_ref.parse::<u32>()
                && let Some(summary) = self.store.get_by_id(ItemId(num))
            {
                if !locked.is_empty() && summary.folders.iter().any(|f| locked.contains(f)) {
                    continue;
                }
                let path = self
                    .item_media_paths
                    .get(&summary.id)
                    .map(|(p, _)| p.clone());
                self.board.item_meta_cache.insert(
                    item_ref.clone(),
                    ResolvedBoardItem {
                        local_id: Some(summary.id),
                        name: summary.name.clone(),
                        ext: summary.ext.clone(),
                        natural_w: summary.width,
                        natural_h: summary.height,
                        folders: summary.folders.clone(),
                        media_path: path,
                        swatch: summary.palettes.first().map(|p| (p.r, p.g, p.b)),
                    },
                );
            }
        }
    }
}

/// Returns `true` when the board list or any board's multiset of `item_id` references changed.
/// Fast-paths the common case (pan, zoom, card move/resize/flip/rotate/note) in O(N) with zero
/// allocations.
fn boards_item_refs_changed(old: &[Moodboard], new: &[Moodboard]) -> bool {
    if old.len() != new.len() {
        return true;
    }
    let fast_same = old.iter().zip(new.iter()).all(|(a, b)| {
        a.id == b.id
            && a.items.len() == b.items.len()
            && a.items
                .iter()
                .zip(b.items.iter())
                .all(|(ia, ib)| ia.item_id == ib.item_id)
    });
    if fast_same {
        return false;
    }
    fn to_map(boards: &[Moodboard]) -> HashMap<&str, HashMap<&str, usize>> {
        let mut map: HashMap<&str, HashMap<&str, usize>> = HashMap::with_capacity(boards.len());
        for b in boards {
            let mut counts: HashMap<&str, usize> = HashMap::with_capacity(b.items.len());
            for it in &b.items {
                *counts.entry(it.item_id.as_str()).or_insert(0) += 1;
            }
            map.insert(b.id.as_str(), counts);
        }
        map
    }
    to_map(old) != to_map(new)
}

// ── Keyboard Shortcuts for Canvas Mode ─────────────────────────────────────────────────────

/// Handles keyboard shortcuts while `ActiveView::Board` is active. Returns `true` when consumed.
/// Note: `Key::Escape` is handled in the main window Escape chain (so open popovers/editors
/// always dismiss before board deselection).
pub fn handle_board_key(state: &mut DesktopState, event: &KeyEvent) -> bool {
    if state.active_view != ActiveView::Board {
        return false;
    }
    // Always consume Ctrl+A / Cmd+A on the moodboard canvas so it selects visible unlocked
    // board cards and NEVER falls through to `state.select_all_items()` on the hidden grid.
    let is_select_all = event.is_command('a')
        || ((event.mods.ctrl || event.mods.cmd)
            && !event.mods.alt
            && !event.mods.shift
            && matches!(&event.key, Key::Text(s) if s.eq_ignore_ascii_case("a")));
    if is_select_all {
        state.select_all_board_items();
        return true;
    }
    let no_mod = !event.mods.ctrl && !event.mods.cmd && !event.mods.alt;
    match &event.key {
        Key::Text(s) if s == " " && no_mod => {
            state.board.space_panning = true;
            true
        }
        // Always consume Delete/Backspace on the moodboard canvas so it can NEVER fall through
        // to trash a hidden Grid selection, even when nothing is selected or Read-Only Mode is on.
        Key::Delete | Key::Backspace if no_mod => {
            state.remove_selected_board_item();
            true
        }
        Key::Enter if no_mod && state.board.crop_session.is_some() => {
            state.commit_board_crop();
            true
        }
        Key::Text(s) if no_mod => match s.as_str() {
            "c" | "C" => state.toggle_board_crop(),
            "f" | "F" | "0" => {
                state.fit_active_board();
                true
            }
            "n" | "N" => {
                state.open_create_board_note(None);
                true
            }
            "h" | "H" => state.toggle_selected_board_item_flip_h(),
            "g" | "G" => state.toggle_selected_board_item_grayscale(),
            "r" => state.rotate_selected_board_item(90.0),
            "R" => state.rotate_selected_board_item(-90.0),
            "]" => state.bring_selected_board_items_to_front(),
            "[" => state.send_selected_board_item_to_back(),
            "+" | "=" => {
                state.zoom_active_board_by(1.25, None);
                true
            }
            "-" | "_" => {
                state.zoom_active_board_by(0.8, None);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// Releases Space-panning mode when Space comes up.
pub fn handle_board_key_up(state: &mut DesktopState, event: &KeyEvent) -> bool {
    if matches!(&event.key, Key::Text(s) if s == " ") && state.board.space_panning {
        state.board.space_panning = false;
        return true;
    }
    false
}

// ── Canvas Rendering ───────────────────────────────────────────────────────────────────────

/// Main PureRef-style infinite canvas view rendered inside the desktop workspace when
/// `state.active_view == ActiveView::Board`.
pub fn board_canvas_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    _cx: &mut Cx<DesktopState>,
) -> El {
    let Some(board) = state.active_board() else {
        return empty_no_board_view(theme);
    };

    let bg = board
        .background_hex
        .as_deref()
        .and_then(parse_hex_color)
        .unwrap_or_else(|| {
            if theme.dark {
                rgba(22, 23, 27, 1.0)
            } else {
                rgba(235, 238, 244, 1.0)
            }
        });

    let vx = board.viewport_x;
    let vy = board.viewport_y;
    let zoom = board
        .viewport_zoom
        .clamp(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM);

    let locked_folders = state.locked_folder_ids_set();
    let ordered_indices = state.cached_visible_board_order(board, &locked_folders);

    let mut canvas = el()
        .key("board-canvas")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(bg)
        .clip_soft(0.0)
        .cursor(if state.board.space_panning {
            Cursor::Grab
        } else {
            Cursor::Default
        })
        .pointer_buttons([PointerButton::Middle])
        .on_layout_tx(|s: &mut DesktopState, rect: [f32; 4], _tx: &mut Tx| {
            s.board.canvas_rect = rect;
        })
        .on_drag(|s: &mut DesktopState, drag: &mut Drag, tx: &mut Tx| {
            handle_canvas_pan_drag(s, drag, tx);
        })
        .on_wheel(|s: &mut DesktopState, ev: WheelEvent, _tx: &mut Tx| {
            if ev.dy.abs() < 0.01 {
                return false;
            }
            let factor = if ev.precise {
                (1.0 + ev.dy * 0.004).clamp(0.75, 1.35)
            } else if ev.dy > 0.0 {
                1.14
            } else {
                1.0 / 1.14
            };
            s.zoom_active_board_by(factor, Some((ev.x, ev.y)));
            true
        })
        .on_magnify(|s: &mut DesktopState, ev: MagnifyEvent, _tx: &mut Tx| {
            let factor = (1.0 + ev.delta).clamp(0.5, 2.0);
            if (factor - 1.0).abs() < 0.0005 {
                return true;
            }
            s.zoom_active_board_by(factor, Some((ev.x, ev.y)));
            true
        })
        .on_secondary_press(|s: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
            s.board.close_popovers();
            let local_x = press.x - s.board.canvas_rect[0];
            let local_y = press.y - s.board.canvas_rect[1];
            let world_pos = s.active_board().map(|b| {
                screen_to_world(
                    local_x,
                    local_y,
                    b.viewport_x,
                    b.viewport_y,
                    b.viewport_zoom,
                )
            });
            let writable = !s.prefs.read_only_mode && !s.board.load_failed;
            let has_visible = s.visible_board_item_count() > 0;
            let exporting = s.board.is_exporting();
            let menu = PopupMenu::new()
                .item(PopupItem::new("add-note", "Add Sticky Note…").enabled(writable))
                .separator()
                .item(PopupItem::new("fit", "Fit All").enabled(has_visible))
                .item(
                    PopupItem::new("arrange", "Auto-Arrange Grid").enabled(writable && has_visible),
                )
                .separator()
                .item(
                    PopupItem::new("export-png", "Export Board as PNG…")
                        .enabled(has_visible && !exporting),
                )
                .item(
                    PopupItem::new("export-pdf", "Export Board as PDF…")
                        .enabled(has_visible && !exporting),
                );
            crate::popup::file_menu(s, tx, menu, press, move |s, picked, tx| match picked {
                Some("add-note") => {
                    s.open_create_board_note(world_pos);
                }
                Some("fit") => s.fit_active_board(),
                Some("arrange") => {
                    s.auto_arrange_active_board();
                }
                Some("export-png") => {
                    s.begin_export_active_board(BoardExportFormat::Png, tx);
                }
                Some("export-pdf") => {
                    s.begin_export_active_board(BoardExportFormat::Pdf, tx);
                }
                _ => {}
            });
        });

    let (canvas_w, canvas_h) = state.board_viewport_size();
    let viewport =
        visible_world_viewport(vx, vy, zoom, canvas_w, canvas_h, VIEWPORT_CULL_MARGIN_PT);
    let show_handles = state.board.selected_count() == 1 && state.board.crop_session.is_none();

    if ordered_indices.is_empty() {
        canvas = canvas.child(empty_board_hint(board, theme));
    } else {
        for &idx in ordered_indices.iter() {
            let item = &board.items[idx];
            let selected = state.board.is_selected(&item.id);
            let dragged = match &state.board.drag {
                Some(BoardDrag::MoveItems { items, .. }) => items.contains_key(&item.id),
                Some(BoardDrag::ResizeItem { item_id, .. }) => item_id == &item.id,
                Some(BoardDrag::CropHandle { card_id, .. }) => card_id == &item.id,
                _ => false,
            };
            let cropping = state
                .board
                .crop_session
                .as_ref()
                .is_some_and(|c| c.board_id == board.id && c.card_id == item.id);
            if !selected && !dragged && !cropping && !board_item_intersects_viewport(item, viewport)
            {
                continue;
            }
            canvas = canvas.child(render_board_item(
                state,
                &board.id,
                item,
                vx,
                vy,
                zoom,
                selected,
                selected && show_handles && !cropping,
                theme,
            ));
        }
    }
    drop(ordered_indices);

    if let Some(BoardDrag::Marquee {
        start_sx,
        start_sy,
        cur_sx,
        cur_sy,
        ..
    }) = &state.board.drag
    {
        let mw = (cur_sx - start_sx).abs();
        let mh = (cur_sy - start_sy).abs();
        if mw > 1.0 || mh > 1.0 {
            let left = start_sx.min(*cur_sx);
            let top = start_sy.min(*cur_sy);
            canvas = canvas.child(
                el().key("board-marquee")
                    .instant_changes()
                    .absolute(left, top)
                    .w(mw.max(1.0))
                    .h(mh.max(1.0))
                    .radius(2.0)
                    .fill(theme.accent.alpha(0.16))
                    .border(1.5, theme.accent.alpha(0.85)),
            );
        }
    }

    if state.board.crop_session.is_some() {
        canvas = canvas.child(crop_action_pill(state, theme));
    } else if state.board.arrange_menu_open {
        canvas = canvas.child(arrange_popover(state, board, &locked_folders, theme));
    } else if state.board.opacity_menu_open {
        canvas = canvas.child(opacity_popover(state, board, &locked_folders, theme));
    } else if state.board.export_menu_open {
        canvas = canvas.child(export_popover(state, board, &locked_folders, theme));
    }

    canvas = canvas.child(floating_board_toolbar(state, board, &locked_folders, theme));

    col()
        .key("board-root")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .child(canvas)
}

fn update_marquee_selection(state: &mut DesktopState, cur_sx: f32, cur_sy: f32) {
    let Some((start_sx, start_sy, additive, base_selection, base_anchor)) =
        (match &mut state.board.drag {
            Some(BoardDrag::Marquee {
                start_sx,
                start_sy,
                cur_sx: stored_x,
                cur_sy: stored_y,
                additive,
                base_selection,
                base_anchor,
            }) => {
                *stored_x = cur_sx;
                *stored_y = cur_sy;
                Some((
                    *start_sx,
                    *start_sy,
                    *additive,
                    base_selection.clone(),
                    base_anchor.clone(),
                ))
            }
            _ => None,
        })
    else {
        return;
    };

    let locked = state.locked_folder_ids_set();
    let hit_ids: Vec<String> = state
        .active_board()
        .map(|board| {
            let rect = marquee_world_rect(
                start_sx,
                start_sy,
                cur_sx,
                cur_sy,
                board.viewport_x,
                board.viewport_y,
                board.viewport_zoom,
            );
            board
                .items
                .iter()
                .filter(|it| {
                    !state.board_item_is_locked(it, &locked)
                        && board_item_world_bounds(it).intersects(rect)
                })
                .map(|it| it.id.clone())
                .collect()
        })
        .unwrap_or_default();

    let mut next_sel = if additive {
        base_selection
    } else {
        HashSet::new()
    };
    let last_hit = hit_ids.last().cloned();
    for id in hit_ids {
        next_sel.insert(id);
    }
    let next_anchor = last_hit
        .or(base_anchor)
        .filter(|id| next_sel.contains(id))
        .or_else(|| next_sel.iter().next().cloned());
    state.board.selected_item_ids = next_sel;
    state.board.selection_anchor_id = next_anchor;
}

fn handle_canvas_pan_drag(state: &mut DesktopState, drag: &mut Drag, tx: &mut Tx) {
    match drag.phase {
        Phase::Down => {
            state.board.close_popovers();
            let pan_gesture = tx.button() == PointerButton::Middle || state.board.space_panning;
            if pan_gesture {
                if let Some(board) = state.active_board() {
                    state.board.drag = Some(BoardDrag::Pan {
                        start_vx: board.viewport_x,
                        start_vy: board.viewport_y,
                    });
                }
                return;
            }
            if tx.button() == PointerButton::Primary {
                if state.board.crop_session.is_some() {
                    state.commit_board_crop();
                    return;
                }
                let additive = tx.mods().shift;
                let base_selection = state.board.selected_item_ids.clone();
                let base_anchor = state.board.selection_anchor_id.clone();
                if !additive {
                    state.board.clear_selection();
                }
                state.board.drag = Some(BoardDrag::Marquee {
                    start_sx: drag.start_x,
                    start_sy: drag.start_y,
                    cur_sx: drag.start_x,
                    cur_sy: drag.start_y,
                    additive,
                    base_selection,
                    base_anchor,
                });
            }
        }
        Phase::Move => match state.board.drag {
            Some(BoardDrag::Pan { start_vx, start_vy }) => {
                if let Some(board) = state.active_board_mut() {
                    let z = board.viewport_zoom.max(MIN_VIEWPORT_ZOOM);
                    board.viewport_x =
                        (start_vx - drag.dx / z).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
                    board.viewport_y =
                        (start_vy - drag.dy / z).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
                }
            }
            Some(BoardDrag::Marquee { .. }) => {
                update_marquee_selection(state, drag.start_x + drag.dx, drag.start_y + drag.dy);
            }
            _ => {}
        },
        Phase::Up => match state.board.drag.clone() {
            Some(BoardDrag::Pan { start_vx, start_vy }) => {
                state.board.drag = None;
                if drag.cancelled() {
                    if let Some(board) = state.active_board_mut() {
                        board.viewport_x = start_vx;
                        board.viewport_y = start_vy;
                    }
                } else if drag.dx.abs() > 0.5 || drag.dy.abs() > 0.5 {
                    state.mark_boards_dirty();
                }
            }
            Some(BoardDrag::Marquee {
                base_selection,
                base_anchor,
                ..
            }) => {
                if drag.cancelled() {
                    state.board.drag = None;
                    state.board.selected_item_ids = base_selection;
                    state.board.selection_anchor_id = base_anchor;
                } else {
                    if drag.dx.abs() > 2.0 || drag.dy.abs() > 2.0 {
                        update_marquee_selection(
                            state,
                            drag.start_x + drag.dx,
                            drag.start_y + drag.dy,
                        );
                    }
                    state.board.drag = None;
                }
            }
            _ => {}
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn render_board_item(
    state: &DesktopState,
    board_id: &str,
    item: &BoardItem,
    vx: f32,
    vy: f32,
    zoom: f32,
    selected: bool,
    show_handles: bool,
    theme: &PhoenixTheme,
) -> El {
    let active_crop = state
        .board
        .crop_session
        .as_ref()
        .filter(|s| s.board_id == board_id && s.card_id == item.id);
    let is_cropping = active_crop.is_some();
    let (render_x, render_y, render_w, render_h) = match active_crop {
        Some(session) => session.full_rect,
        None => (item.x, item.y, item.width, item.height),
    };
    let (sx, sy) = world_to_screen(render_x, render_y, vx, vy, zoom);
    let sw = (render_w * zoom).max(8.0);
    let sh = (render_h * zoom).max(8.0);
    let is_sticky = item.is_sticky_note();

    let meta = (!is_sticky)
        .then(|| state.board.item_meta_cache.get(&item.item_id))
        .flatten();
    // Decode capped tile-sized bitmaps (and optional Rec.709 grayscale conversion) off the UI
    // thread so multi-megapixel board items never stall pan/zoom/drag frames. While inline crop
    // mode is active for this card, render the uncropped source tile under the crop overlay so
    // the user can both tighten and widen the crop freely.
    let pixels = meta.and_then(|m| m.media_path.as_ref()).and_then(|path| {
        let edit = ItemEdit {
            flip_h: item.flip_h,
            crop: if is_cropping { None } else { item.crop },
            ..ItemEdit::default()
        };
        assets::load_board_tile_async(path, edit, item.grayscale, state.waker.clone())
    });

    let item_id_for_drag = item.id.clone();
    let item_id_for_dbl = item.id.clone();
    let item_id_for_menu = item.id.clone();
    let local_id = meta.and_then(|m| m.local_id);

    let mut card = el()
        .key(format!("board-item-{}", item.id))
        .absolute(sx, sy)
        .w(sw)
        .h(sh)
        .rotate(item.rotation_deg.to_radians())
        .opacity(item.opacity.clamp(0.0, 1.0))
        .radius(if is_sticky { 8.0 } else { 4.0 })
        .clip_rounded(if is_sticky { 8.0 } else { 4.0 })
        .shadow(
            if selected || is_cropping { 10.0 } else { 4.0 },
            if selected || is_cropping { 26.0 } else { 14.0 },
            rgba(0, 0, 0, if selected || is_cropping { 0.55 } else { 0.36 }),
        )
        .border(
            if selected || is_cropping { 2.0 } else { 1.0 },
            if selected || is_cropping {
                theme.accent
            } else if is_sticky {
                rgba(217, 175, 65, 0.75)
            } else {
                rgba(255, 255, 255, 0.14)
            },
        )
        .cursor(if state.board.space_panning {
            Cursor::Grab
        } else if is_cropping {
            Cursor::Default
        } else {
            Cursor::Move
        })
        .pointer_buttons([PointerButton::Middle])
        .instant_changes()
        .on_drag(move |s: &mut DesktopState, drag: &mut Drag, tx: &mut Tx| {
            // Middle-mouse drag or Space+drag pans the canvas even when starting over an item.
            if tx.button() == PointerButton::Middle || s.board.space_panning {
                handle_canvas_pan_drag(s, drag, tx);
                return;
            }
            if let Some(session) = &s.board.crop_session {
                if session.card_id == item_id_for_drag {
                    // Keep the card anchored while cropping; handles & crop frame own drags.
                    return;
                }
                if drag.phase == Phase::Down {
                    s.commit_board_crop();
                }
            }
            match drag.phase {
                Phase::Down => {
                    s.board.close_popovers();
                    if tx.mods().shift {
                        s.board.toggle_selected(item_id_for_drag.clone());
                        s.board.drag = None;
                        return;
                    }
                    if !s.board.is_selected(&item_id_for_drag) {
                        s.board.select_single(item_id_for_drag.clone());
                    } else {
                        s.board.selection_anchor_id = Some(item_id_for_drag.clone());
                    }
                    if s.prefs.read_only_mode {
                        return;
                    }
                    let selected_ids = s.unlocked_selected_board_item_ids();
                    if selected_ids.is_empty() {
                        return;
                    }
                    let sel_set: HashSet<String> = selected_ids.into_iter().collect();
                    if let Some(board) = s.active_board() {
                        let before_snapshot = board.items.clone();
                        let items: HashMap<String, (f32, f32)> = board
                            .items
                            .iter()
                            .filter(|it| sel_set.contains(&it.id))
                            .map(|it| (it.id.clone(), (it.x, it.y)))
                            .collect();
                        if !items.is_empty() {
                            s.board.drag = Some(BoardDrag::MoveItems {
                                items,
                                before_snapshot,
                            });
                        }
                    }
                }
                Phase::Move => {
                    if s.prefs.read_only_mode {
                        return;
                    }
                    let BoardUiState {
                        boards,
                        active_board_id,
                        drag: active_drag,
                        ..
                    } = &mut s.board;
                    if let Some(BoardDrag::MoveItems { items, .. }) = active_drag
                        && let Some(active_id) = active_board_id.as_deref()
                        && let Some(board) = boards.iter_mut().find(|b| b.id == active_id)
                    {
                        let z = board.viewport_zoom.max(MIN_VIEWPORT_ZOOM);
                        let dx_world = drag.dx / z;
                        let dy_world = drag.dy / z;
                        for it in &mut board.items {
                            if let Some(&(start_x, start_y)) = items.get(&it.id) {
                                it.x = (start_x + dx_world).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
                                it.y = (start_y + dy_world).clamp(-MAX_COORD_ABS, MAX_COORD_ABS);
                            }
                        }
                    }
                }
                Phase::Up => {
                    if let Some(BoardDrag::MoveItems {
                        items,
                        before_snapshot,
                    }) = s.board.drag.take()
                    {
                        if drag.cancelled() || s.prefs.read_only_mode {
                            if let Some(board) = s.active_board_mut() {
                                for it in &mut board.items {
                                    if let Some(&(start_x, start_y)) = items.get(&it.id) {
                                        it.x = start_x;
                                        it.y = start_y;
                                    }
                                }
                            }
                        } else if drag.dx.abs() > 0.5 || drag.dy.abs() > 0.5 {
                            let count = items.len();
                            if let Some((board_id, after_snapshot)) =
                                s.active_board().map(|b| (b.id.clone(), b.items.clone()))
                            {
                                s.record_board_items_undo(
                                    if count == 1 {
                                        "Move card".to_string()
                                    } else {
                                        format!("Move {count} cards")
                                    },
                                    board_id,
                                    before_snapshot,
                                    after_snapshot,
                                );
                            }
                            s.mark_boards_dirty();
                        }
                    }
                }
            }
        })
        .on_double_press(move |s: &mut DesktopState| {
            if s.board
                .crop_session
                .as_ref()
                .is_some_and(|c| c.card_id == item_id_for_dbl)
            {
                s.commit_board_crop();
                return;
            }
            s.cancel_board_crop();
            if is_sticky {
                s.open_edit_board_note(&item_id_for_dbl);
            } else if let Some(id) = local_id
                && s.store.get_by_id(id).is_some()
            {
                s.select_single(id);
                s.viewer_open = true;
            }
        })
        .on_secondary_press(
            move |s: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
                s.board.close_popovers();
                if s.board
                    .crop_session
                    .as_ref()
                    .is_some_and(|c| c.card_id != item_id_for_menu)
                {
                    s.cancel_board_crop();
                }
                if !s.board.is_selected(&item_id_for_menu) {
                    s.board.select_single(item_id_for_menu.clone());
                } else {
                    s.board.selection_anchor_id = Some(item_id_for_menu.clone());
                }
                let selected_ids = s.unlocked_selected_board_item_ids();
                let sel_count = selected_ids.len();
                let sel_set: HashSet<String> = selected_ids.into_iter().collect();
                let writable = !s.prefs.read_only_mode && !s.board.load_failed;
                let cropping_this = s
                    .board
                    .crop_session
                    .as_ref()
                    .is_some_and(|c| c.card_id == item_id_for_menu);
                let (flip_on, gray_on, common_opacity, has_existing_note, has_existing_crop) = s
                    .active_board()
                    .map(|b| {
                        let mut any = false;
                        let mut all_flip = true;
                        let mut all_gray = true;
                        let mut first_op: Option<f32> = None;
                        let mut same_op = true;
                        let mut target_has_note = false;
                        let mut target_has_crop = false;
                        for it in b.items.iter().filter(|it| sel_set.contains(&it.id)) {
                            any = true;
                            all_flip &= it.flip_h;
                            all_gray &= it.grayscale;
                            if it.id == item_id_for_menu {
                                target_has_note =
                                    it.note.as_deref().is_some_and(|n| !n.trim().is_empty());
                                target_has_crop = it.crop.is_some();
                            }
                            match first_op {
                                None => first_op = Some(it.opacity),
                                Some(prev) if (prev - it.opacity).abs() > 0.02 => same_op = false,
                                _ => {}
                            }
                        }
                        if any {
                            (
                                all_flip,
                                all_gray,
                                if same_op { first_op } else { None },
                                target_has_note,
                                target_has_crop,
                            )
                        } else {
                            (false, false, None, false, false)
                        }
                    })
                    .unwrap_or((false, false, None, false, false));
                let remove_label = if sel_count > 1 {
                    format!("Remove {sel_count} Items from Board")
                } else {
                    "Remove from Board".to_string()
                };
                let opacity_menu = PopupMenu::new()
                    .item(
                        PopupItem::new("opacity-100", "100%")
                            .checked(common_opacity.is_some_and(|o| (o - 1.0).abs() <= 0.02)),
                    )
                    .item(
                        PopupItem::new("opacity-75", "75%")
                            .checked(common_opacity.is_some_and(|o| (o - 0.75).abs() <= 0.02)),
                    )
                    .item(
                        PopupItem::new("opacity-50", "50%")
                            .checked(common_opacity.is_some_and(|o| (o - 0.50).abs() <= 0.02)),
                    )
                    .item(
                        PopupItem::new("opacity-25", "25%")
                            .checked(common_opacity.is_some_and(|o| (o - 0.25).abs() <= 0.02)),
                    )
                    .item(
                        PopupItem::new("opacity-10", "10%")
                            .checked(common_opacity.is_some_and(|o| (o - 0.10).abs() <= 0.02)),
                    );

                let mut menu = PopupMenu::new();
                if sel_count == 1 {
                    let note_label = if is_sticky {
                        "Edit Note…"
                    } else if has_existing_note {
                        "Edit Caption…"
                    } else {
                        "Add Caption…"
                    };
                    menu = menu.item(PopupItem::new("edit-note", note_label));
                    if !is_sticky {
                        menu = menu.item(
                            PopupItem::new("crop", "Crop")
                                .enabled(writable)
                                .checked(cropping_this),
                        );
                        if has_existing_crop {
                            menu = menu
                                .item(PopupItem::new("reset-crop", "Reset Crop").enabled(writable));
                        }
                    }
                    menu = menu.separator();
                }
                menu = menu
                    .submenu("Opacity", opacity_menu)
                    .separator()
                    .item(PopupItem::new("flip", "Flip Horizontal").checked(flip_on))
                    .item(PopupItem::new("grayscale", "Grayscale").checked(gray_on))
                    .item(PopupItem::new("rotate-cw", "Rotate 90° CW"))
                    .item(PopupItem::new("rotate-ccw", "Rotate 90° CCW"))
                    .separator()
                    .item(PopupItem::new("front", "Bring to Front"))
                    .item(PopupItem::new("back", "Send to Back"));
                if !is_sticky && local_id.is_some() {
                    menu = menu
                        .separator()
                        .item(PopupItem::new("open-viewer", "Open in Viewer"));
                }
                menu = menu
                    .separator()
                    .item(PopupItem::new("remove", remove_label));
                let target_id = item_id_for_menu.clone();
                crate::popup::file_menu(s, tx, menu, press, move |s, picked, _tx| {
                    let Some(picked) = picked else {
                        return;
                    };
                    if !s.board.is_selected(&target_id) {
                        s.board.select_single(target_id.clone());
                    }
                    match picked {
                        "edit-note" => {
                            s.open_edit_board_note(&target_id);
                        }
                        "crop" => {
                            s.toggle_board_crop();
                        }
                        "reset-crop" => {
                            s.reset_selected_board_item_crop();
                        }
                        "opacity-100" => {
                            s.set_selected_board_items_opacity(1.0);
                        }
                        "opacity-75" => {
                            s.set_selected_board_items_opacity(0.75);
                        }
                        "opacity-50" => {
                            s.set_selected_board_items_opacity(0.50);
                        }
                        "opacity-25" => {
                            s.set_selected_board_items_opacity(0.25);
                        }
                        "opacity-10" => {
                            s.set_selected_board_items_opacity(0.10);
                        }
                        "flip" => {
                            s.toggle_selected_board_item_flip_h();
                        }
                        "grayscale" => {
                            s.toggle_selected_board_item_grayscale();
                        }
                        "rotate-cw" => {
                            s.rotate_selected_board_item(90.0);
                        }
                        "rotate-ccw" => {
                            s.rotate_selected_board_item(-90.0);
                        }
                        "front" => {
                            s.bring_selected_board_items_to_front();
                        }
                        "back" => {
                            s.send_selected_board_item_to_back();
                        }
                        "open-viewer" => {
                            s.cancel_board_crop();
                            if let Some(id) = local_id
                                && s.store.get_by_id(id).is_some()
                            {
                                s.select_single(id);
                                s.viewer_open = true;
                            }
                        }
                        "remove" => {
                            s.remove_selected_board_item();
                        }
                        _ => {}
                    }
                });
            },
        );

    if is_sticky {
        let to_gray = |r: u8, g: u8, b: u8| {
            let l = ((u32::from(r) * 54 + u32::from(g) * 183 + u32::from(b) * 19 + 128) >> 8) as u8;
            (l, l, l)
        };
        let (bg_r, bg_g, bg_b) = if item.grayscale {
            to_gray(254, 243, 199)
        } else {
            (254, 243, 199)
        };
        let (hdr_r, hdr_g, hdr_b) = if item.grayscale {
            to_gray(245, 222, 138)
        } else {
            (245, 222, 138)
        };
        let (ink_r, ink_g, ink_b) = if item.grayscale {
            to_gray(38, 29, 12)
        } else {
            (38, 29, 12)
        };
        let note_body = item.note.as_deref().unwrap_or("");
        card = card.fill(rgba(bg_r, bg_g, bg_b, 0.98)).child(
            col()
                .key(format!("board-note-card-{}", item.id))
                .w_full()
                .h_full()
                .child(
                    row()
                        .w_full()
                        .h(22.0)
                        .px(8.0)
                        .center_y()
                        .fill(rgba(hdr_r, hdr_g, hdr_b, 0.95))
                        .child(
                            text("NOTE")
                                .font(TYPE_MICRO)
                                .color(rgba(ink_r, ink_g, ink_b, 0.65)),
                        ),
                )
                .child(
                    col().w_full().grow(1.0).min_h(0.0).padding(10.0).child(
                        text(note_body.to_string())
                            .key(format!("board-note-text-{}", item.id))
                            .font(TYPE_BODY_MEDIUM)
                            .color(rgba(ink_r, ink_g, ink_b, 0.94))
                            .w_full()
                            .wrap(),
                    ),
                ),
        );
    } else if let Some(px) = pixels {
        card = card.pixels_fit(&px, SurfaceFit::Fill);
    } else {
        let base_rgb = meta.and_then(|m| m.swatch).unwrap_or((64, 72, 88));
        let fill = if item.grayscale {
            let lum = ((u32::from(base_rgb.0) * 54
                + u32::from(base_rgb.1) * 183
                + u32::from(base_rgb.2) * 19
                + 128)
                >> 8) as u8;
            rgba(lum, lum, lum, 1.0)
        } else {
            rgba(base_rgb.0, base_rgb.1, base_rgb.2, 1.0)
        };
        let label = meta
            .map(|m| m.name.as_str())
            .unwrap_or(item.item_id.as_str());
        let subtitle = meta
            .filter(|m| m.natural_w > 0 && m.natural_h > 0)
            .map(|m| format!("{} × {}", m.natural_w, m.natural_h))
            .or_else(|| {
                meta.map(|m| m.ext.to_ascii_uppercase())
                    .filter(|e| !e.is_empty())
            })
            .unwrap_or_else(|| item.item_id.clone());
        card = card.fill(fill).child(
            col()
                .w_full()
                .h_full()
                .padding(10.0)
                .gap(4.0)
                .center()
                .child(
                    text(label.to_string())
                        .font(TYPE_BODY_MEDIUM)
                        .color(rgba(255, 255, 255, 0.92))
                        .truncate(),
                )
                .child(
                    text(subtitle)
                        .font(TYPE_MICRO_TABULAR)
                        .color(rgba(255, 255, 255, 0.62)),
                ),
        );
    }

    if !is_sticky && let Some(note) = item.note.as_deref().filter(|n| !n.trim().is_empty()) {
        card = card.child(
            el().pin(Some(6.0), None, Some(6.0), Some(6.0))
                .px(6.0)
                .py(3.0)
                .radius(4.0)
                .fill(rgba(12, 13, 16, 0.72))
                .child(
                    text(note.to_string())
                        .font(TYPE_MICRO)
                        .color(rgba(255, 255, 255, 0.90))
                        .truncate(),
                ),
        );
    }

    if let Some(session) = active_crop {
        card = append_crop_overlay(card, session, sw, sh, theme);
    } else if show_handles {
        for corner in [
            ResizeCorner::Nw,
            ResizeCorner::Ne,
            ResizeCorner::Sw,
            ResizeCorner::Se,
        ] {
            card = card.child(resize_handle(item.id.clone(), corner, sw, sh, theme));
        }
    }

    card
}

fn append_crop_overlay(
    mut card: El,
    session: &BoardCropSession,
    sw: f32,
    sh: f32,
    theme: &PhoenixTheme,
) -> El {
    let oriented = session
        .working_crop
        .clamped()
        .to_oriented(0, session.flip_h);
    let (nx, ny, nw, nh) = oriented.to_norm();
    let cx = (nx * sw).clamp(0.0, sw);
    let cy = (ny * sh).clamp(0.0, sh);
    let cw = (nw * sw).clamp(2.0, (sw - cx).max(2.0));
    let ch = (nh * sh).clamp(2.0, (sh - cy).max(2.0));
    let mask = rgba(0, 0, 0, 0.58);

    // Four outer dimming strips masking the cropped-away region.
    if cy > 0.5 {
        card = card.child(
            el().key(format!("board-crop-mask-top-{}", session.card_id))
                .instant_changes()
                .absolute(0.0, 0.0)
                .w(sw)
                .h(cy)
                .fill(mask),
        );
    }
    let bottom_h = (sh - cy - ch).max(0.0);
    if bottom_h > 0.5 {
        card = card.child(
            el().key(format!("board-crop-mask-bot-{}", session.card_id))
                .instant_changes()
                .absolute(0.0, cy + ch)
                .w(sw)
                .h(bottom_h)
                .fill(mask),
        );
    }
    if cx > 0.5 {
        card = card.child(
            el().key(format!("board-crop-mask-left-{}", session.card_id))
                .instant_changes()
                .absolute(0.0, cy)
                .w(cx)
                .h(ch)
                .fill(mask),
        );
    }
    let right_w = (sw - cx - cw).max(0.0);
    if right_w > 0.5 {
        card = card.child(
            el().key(format!("board-crop-mask-right-{}", session.card_id))
                .instant_changes()
                .absolute(cx + cw, cy)
                .w(right_w)
                .h(ch)
                .fill(mask),
        );
    }

    // Interactive crop frame (drag to pan crop box, double-click to commit).
    let card_id_for_move = session.card_id.clone();
    card = card.child(
        el().key(format!("board-crop-frame-{}", session.card_id))
            .instant_changes()
            .absolute(cx, cy)
            .w(cw)
            .h(ch)
            .border(2.0, rgba(255, 255, 255, 0.95))
            .cursor(CropHandle::Move.cursor())
            .on_drag(move |s: &mut DesktopState, drag: &mut Drag, tx: &mut Tx| {
                handle_crop_handle_drag(s, &card_id_for_move, CropHandle::Move, drag, tx);
            })
            .on_double_press(|s: &mut DesktopState| {
                s.commit_board_crop();
            }),
    );

    // Eight resize handles around corners and edge midpoints.
    for handle in [
        CropHandle::N,
        CropHandle::S,
        CropHandle::E,
        CropHandle::W,
        CropHandle::Nw,
        CropHandle::Ne,
        CropHandle::Sw,
        CropHandle::Se,
    ] {
        card = card.child(crop_handle(
            session.card_id.clone(),
            handle,
            cx,
            cy,
            cw,
            ch,
            sw,
            sh,
            session.rotation_deg,
            theme,
        ));
    }

    card
}

fn handle_crop_handle_drag(
    s: &mut DesktopState,
    card_id: &str,
    handle: CropHandle,
    drag: &mut Drag,
    tx: &mut Tx,
) {
    if tx.button() == PointerButton::Middle || s.board.space_panning {
        handle_canvas_pan_drag(s, drag, tx);
        return;
    }
    if s.prefs.read_only_mode {
        return;
    }
    match drag.phase {
        Phase::Down => {
            if let Some(session) = &s.board.crop_session
                && session.card_id == card_id
            {
                s.board.drag = Some(BoardDrag::CropHandle {
                    card_id: card_id.to_string(),
                    handle,
                    start_crop: session.working_crop,
                });
            }
        }
        Phase::Move => {
            let Some((drag_card_id, drag_handle, start_crop)) = (match &s.board.drag {
                Some(BoardDrag::CropHandle {
                    card_id,
                    handle,
                    start_crop,
                }) => Some((card_id.clone(), *handle, *start_crop)),
                _ => None,
            }) else {
                return;
            };
            let zoom = s
                .active_board()
                .map_or(1.0, |b| b.viewport_zoom.max(MIN_VIEWPORT_ZOOM));
            if let Some(session) = s.board.crop_session.as_mut()
                && session.card_id == drag_card_id
            {
                let (_, _, full_w, full_h) = session.full_rect;
                session.working_crop = apply_crop_handle_drag(
                    start_crop,
                    drag_handle,
                    drag.dx / zoom,
                    drag.dy / zoom,
                    full_w,
                    full_h,
                    session.flip_h,
                    session.rotation_deg,
                );
            }
        }
        Phase::Up => {
            if let Some(BoardDrag::CropHandle {
                card_id: drag_card_id,
                start_crop,
                ..
            }) = s.board.drag.take()
                && drag.cancelled()
                && let Some(session) = s.board.crop_session.as_mut()
                && session.card_id == drag_card_id
            {
                session.working_crop = start_crop;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn crop_handle(
    card_id: String,
    handle: CropHandle,
    cx: f32,
    cy: f32,
    cw: f32,
    ch: f32,
    sw: f32,
    sh: f32,
    rotation_deg: f32,
    theme: &PhoenixTheme,
) -> El {
    let (hw, hh, left, top, radius) = match handle {
        CropHandle::Nw => (
            HANDLE_SIZE,
            HANDLE_SIZE,
            (cx - HANDLE_SIZE * 0.5).clamp(0.0, (sw - HANDLE_SIZE).max(0.0)),
            (cy - HANDLE_SIZE * 0.5).clamp(0.0, (sh - HANDLE_SIZE).max(0.0)),
            HANDLE_SIZE * 0.5,
        ),
        CropHandle::Ne => (
            HANDLE_SIZE,
            HANDLE_SIZE,
            (cx + cw - HANDLE_SIZE * 0.5).clamp(0.0, (sw - HANDLE_SIZE).max(0.0)),
            (cy - HANDLE_SIZE * 0.5).clamp(0.0, (sh - HANDLE_SIZE).max(0.0)),
            HANDLE_SIZE * 0.5,
        ),
        CropHandle::Sw => (
            HANDLE_SIZE,
            HANDLE_SIZE,
            (cx - HANDLE_SIZE * 0.5).clamp(0.0, (sw - HANDLE_SIZE).max(0.0)),
            (cy + ch - HANDLE_SIZE * 0.5).clamp(0.0, (sh - HANDLE_SIZE).max(0.0)),
            HANDLE_SIZE * 0.5,
        ),
        CropHandle::Se => (
            HANDLE_SIZE,
            HANDLE_SIZE,
            (cx + cw - HANDLE_SIZE * 0.5).clamp(0.0, (sw - HANDLE_SIZE).max(0.0)),
            (cy + ch - HANDLE_SIZE * 0.5).clamp(0.0, (sh - HANDLE_SIZE).max(0.0)),
            HANDLE_SIZE * 0.5,
        ),
        CropHandle::N => {
            let w = 22.0_f32.min((cw - HANDLE_SIZE).max(10.0));
            let h = 8.0;
            (
                w,
                h,
                (cx + (cw - w) * 0.5).clamp(0.0, (sw - w).max(0.0)),
                (cy - h * 0.5).clamp(0.0, (sh - h).max(0.0)),
                4.0,
            )
        }
        CropHandle::S => {
            let w = 22.0_f32.min((cw - HANDLE_SIZE).max(10.0));
            let h = 8.0;
            (
                w,
                h,
                (cx + (cw - w) * 0.5).clamp(0.0, (sw - w).max(0.0)),
                (cy + ch - h * 0.5).clamp(0.0, (sh - h).max(0.0)),
                4.0,
            )
        }
        CropHandle::W => {
            let w = 8.0;
            let h = 22.0_f32.min((ch - HANDLE_SIZE).max(10.0));
            (
                w,
                h,
                (cx - w * 0.5).clamp(0.0, (sw - w).max(0.0)),
                (cy + (ch - h) * 0.5).clamp(0.0, (sh - h).max(0.0)),
                4.0,
            )
        }
        CropHandle::E => {
            let w = 8.0;
            let h = 22.0_f32.min((ch - HANDLE_SIZE).max(10.0));
            (
                w,
                h,
                (cx + cw - w * 0.5).clamp(0.0, (sw - w).max(0.0)),
                (cy + (ch - h) * 0.5).clamp(0.0, (sh - h).max(0.0)),
                4.0,
            )
        }
        CropHandle::Move => (0.0, 0.0, 0.0, 0.0, 0.0),
    };
    let key = format!("board-crop-handle-{}-{}", card_id, handle.key_suffix());
    el().key(key)
        .absolute(left, top)
        .size(hw, hh)
        .radius(radius)
        .fill(theme.accent)
        .border(1.5, rgba(255, 255, 255, 0.95))
        .cursor(handle.cursor_for_rotation(rotation_deg))
        .instant_changes()
        .on_drag(move |s: &mut DesktopState, drag: &mut Drag, tx: &mut Tx| {
            handle_crop_handle_drag(s, &card_id, handle, drag, tx);
        })
}

fn crop_action_pill(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let can_reset = state
        .board
        .crop_session
        .as_ref()
        .is_some_and(|s| !s.working_crop.is_full());
    let panel = row()
        .key("board-crop-pill")
        .h(36.0)
        .px(10.0)
        .gap(6.0)
        .center_y()
        .radius(12.0)
        .continuous_corners()
        .fill(if theme.dark {
            rgba(28, 30, 36, 0.96)
        } else {
            rgba(255, 255, 255, 0.96)
        })
        .backdrop_blur(18.0)
        .border(
            1.0,
            if theme.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(15, 23, 42, 0.12)
            },
        )
        .shadow(10.0, 28.0, rgba(0, 0, 0, 0.36))
        .child(
            text("Crop Card")
                .font(TYPE_MICRO)
                .color(theme.text_secondary),
        )
        .child(toolbar_divider(theme))
        .child(tool_text_button(
            "board-crop-reset",
            "Reset",
            "Reset crop box to full frame",
            false,
            can_reset,
            theme,
            |s| {
                s.reset_active_crop_session_rect();
            },
        ))
        .child(tool_text_button(
            "board-crop-cancel",
            "Cancel",
            "Cancel crop (Esc)",
            false,
            true,
            theme,
            |s| {
                s.cancel_board_crop();
            },
        ))
        .child(tool_text_button(
            "board-crop-apply",
            "Apply",
            "Apply crop (Enter)",
            true,
            true,
            theme,
            |s| {
                s.commit_board_crop();
            },
        ));

    row()
        .key("board-crop-pill-wrap")
        .instant_changes()
        .pin(Some(0.0), None, Some(0.0), Some(60.0))
        .center()
        .child(panel)
}

fn resize_handle(
    item_id: String,
    corner: ResizeCorner,
    sw: f32,
    sh: f32,
    theme: &PhoenixTheme,
) -> El {
    let half = HANDLE_SIZE * 0.5;
    let left = match corner {
        ResizeCorner::Nw | ResizeCorner::Sw => 2.0,
        ResizeCorner::Ne | ResizeCorner::Se => (sw - HANDLE_SIZE - 2.0).max(2.0),
    };
    let top = match corner {
        ResizeCorner::Nw | ResizeCorner::Ne => 2.0,
        ResizeCorner::Sw | ResizeCorner::Se => (sh - HANDLE_SIZE - 2.0).max(2.0),
    };
    let key = format!("board-handle-{}-{}", item_id, corner.key_suffix());
    el().key(key)
        .absolute(left, top)
        .size(HANDLE_SIZE, HANDLE_SIZE)
        .radius(half)
        .fill(theme.accent)
        .border(1.5, rgba(255, 255, 255, 0.92))
        .cursor(corner.cursor())
        .instant_changes()
        .on_drag(move |s: &mut DesktopState, drag: &mut Drag, _tx: &mut Tx| {
            if s.prefs.read_only_mode {
                return;
            }
            match drag.phase {
                Phase::Down => {
                    if let Some(board) = s.active_board()
                        && let Some(cur) = board.items.iter().find(|it| it.id == item_id)
                    {
                        s.board.drag = Some(BoardDrag::ResizeItem {
                            item_id: item_id.clone(),
                            corner,
                            start_rect: (cur.x, cur.y, cur.width, cur.height),
                            before_snapshot: board.items.clone(),
                        });
                    }
                }
                Phase::Move => {
                    if let Some(BoardDrag::ResizeItem {
                        item_id: drag_id,
                        corner: drag_corner,
                        start_rect,
                        ..
                    }) = &s.board.drag
                        && let Some(board) = s
                            .board
                            .boards
                            .iter_mut()
                            .find(|b| Some(&b.id) == s.board.active_board_id.as_ref())
                    {
                        let z = board.viewport_zoom.max(MIN_VIEWPORT_ZOOM);
                        let keep_aspect = board
                            .items
                            .iter()
                            .find(|it| it.id == *drag_id)
                            .is_none_or(|it| !it.is_sticky_note());
                        let (nx, ny, nw, nh) = apply_corner_resize(
                            *start_rect,
                            *drag_corner,
                            drag.dx / z,
                            drag.dy / z,
                            keep_aspect,
                        );
                        if let Some(it) = board.items.iter_mut().find(|it| it.id == *drag_id) {
                            it.x = nx;
                            it.y = ny;
                            it.width = nw;
                            it.height = nh;
                        }
                    }
                }
                Phase::Up => {
                    if let Some(BoardDrag::ResizeItem {
                        item_id: drag_id,
                        start_rect,
                        before_snapshot,
                        ..
                    }) = s.board.drag.take()
                    {
                        if drag.cancelled() {
                            if let Some(board) = s.active_board_mut()
                                && let Some(it) = board.items.iter_mut().find(|it| it.id == drag_id)
                            {
                                it.x = start_rect.0;
                                it.y = start_rect.1;
                                it.width = start_rect.2;
                                it.height = start_rect.3;
                            }
                        } else if drag.dx.abs() > 0.5 || drag.dy.abs() > 0.5 {
                            if let Some((board_id, after_snapshot)) =
                                s.active_board().map(|b| (b.id.clone(), b.items.clone()))
                            {
                                s.record_board_items_undo(
                                    "Resize card",
                                    board_id,
                                    before_snapshot,
                                    after_snapshot,
                                );
                            }
                            s.mark_boards_dirty();
                        }
                    }
                }
            }
        })
}

fn floating_board_toolbar(
    state: &DesktopState,
    board: &Moodboard,
    locked_folders: &[FolderId],
    theme: &PhoenixTheme,
) -> El {
    let selected_items: Vec<&BoardItem> = board
        .items
        .iter()
        .filter(|it| {
            state.board.is_selected(&it.id) && !state.board_item_is_locked(it, locked_folders)
        })
        .collect();
    let visible_count = board
        .items
        .iter()
        .filter(|it| !state.board_item_is_locked(it, locked_folders))
        .count();
    let has_visible = visible_count > 0;
    let sel_count = selected_items.len();
    let has_sel = sel_count > 0;
    let can_align = if sel_count >= 2 {
        true
    } else {
        visible_count >= 2
    };
    let flip_on = has_sel && selected_items.iter().all(|i| i.flip_h);
    let gray_on = has_sel && selected_items.iter().all(|i| i.grayscale);
    let avg_opacity = if has_sel {
        selected_items
            .iter()
            .map(|i| i.opacity.clamp(0.0, 1.0))
            .sum::<f32>()
            / sel_count as f32
    } else {
        1.0
    };
    let opacity_pct = (avg_opacity * 100.0).round() as u32;
    let opacity_label = if has_sel {
        format!("{opacity_pct}%")
    } else {
        "Opacity".to_string()
    };
    let writable = !state.prefs.read_only_mode && !state.board.load_failed;
    let is_cropping = state.board.crop_session.is_some();
    let can_crop =
        is_cropping || (writable && sel_count == 1 && !selected_items[0].is_sticky_note());
    let zoom_pct = (board.viewport_zoom * 100.0).round() as u32;
    let pin_on = state.prefs.always_on_top;
    let arrange_tooltip = if sel_count >= 2 {
        format!("Pack {sel_count} Selected Cards")
    } else {
        "Auto-Arrange Grid".to_string()
    };

    let mut bar = row()
        .key("board-toolbar")
        .h(38.0)
        .px(8.0)
        .gap(4.0)
        .center_y()
        .radius(12.0)
        .continuous_corners()
        .fill(if theme.dark {
            rgba(28, 30, 36, 0.90)
        } else {
            rgba(255, 255, 255, 0.92)
        })
        .backdrop_blur(18.0)
        .border(
            1.0,
            if theme.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(15, 23, 42, 0.10)
            },
        )
        .shadow(10.0, 28.0, rgba(0, 0, 0, 0.32));

    if sel_count >= 2 {
        bar = bar
            .child(
                el().key("board-selection-badge")
                    .h(24.0)
                    .px(8.0)
                    .radius(ui::RADIUS_CONTROL)
                    .center()
                    .fill(theme.accent.alpha(0.18))
                    .child(
                        text(format!("{sel_count} selected"))
                            .font(TYPE_MICRO_TABULAR)
                            .color(theme.accent),
                    ),
            )
            .child(toolbar_divider(theme));
    }

    let bar = bar
        .child(tool_text_button(
            "board-tool-add-note",
            "+ Note",
            "Add Sticky Note (N)",
            false,
            writable,
            theme,
            |s| {
                s.open_create_board_note(None);
            },
        ))
        .child(toolbar_divider(theme))
        .child(tool_button(
            "board-tool-flip",
            "Flip Horizontal (H)",
            &assets::FLIP_H,
            flip_on,
            has_sel,
            theme,
            |s| {
                s.toggle_selected_board_item_flip_h();
            },
        ))
        .child(tool_text_button(
            "board-tool-grayscale",
            "B&W",
            "Toggle Grayscale (G)",
            gray_on,
            has_sel,
            theme,
            |s| {
                s.toggle_selected_board_item_grayscale();
            },
        ))
        .child(tool_button(
            "board-tool-rotate",
            "Rotate 90° (R)",
            &assets::ROTATE_CW,
            false,
            has_sel,
            theme,
            |s| {
                s.rotate_selected_board_item(90.0);
            },
        ))
        .child(tool_button(
            "board-tool-crop",
            if is_cropping {
                "Exit Crop (C / Esc)"
            } else {
                "Crop Card (C)"
            },
            &crate::viewer::edit::CROP,
            is_cropping,
            can_crop,
            theme,
            |s| {
                s.toggle_board_crop();
            },
        ))
        .child(tool_text_button(
            "board-tool-opacity",
            &opacity_label,
            "Adjust Card Opacity",
            state.board.opacity_menu_open && has_sel,
            has_sel && writable,
            theme,
            |s| {
                s.cancel_board_crop();
                let next = !s.board.opacity_menu_open;
                s.board.close_popovers();
                s.board.opacity_menu_open = next;
            },
        ))
        .child(tool_button(
            "board-tool-remove",
            "Remove from Board (Del — keeps library item)",
            &assets::TRASH,
            false,
            has_sel,
            theme,
            |s| {
                s.remove_selected_board_item();
            },
        ))
        .child(toolbar_divider(theme))
        .child(tool_text_button(
            "board-tool-arrange-menu",
            "Align",
            if sel_count >= 2 {
                "Align, Normalize & Pack Selected"
            } else {
                "Align, Normalize & Pack Visible"
            },
            state.board.arrange_menu_open,
            can_align,
            theme,
            |s| {
                s.cancel_board_crop();
                let next = !s.board.arrange_menu_open;
                s.board.close_popovers();
                s.board.arrange_menu_open = next;
            },
        ))
        .child(tool_button(
            "board-tool-arrange",
            &arrange_tooltip,
            &assets::GRID_LAYOUT,
            false,
            has_visible,
            theme,
            |s| {
                s.board.close_popovers();
                s.auto_arrange_active_board();
            },
        ))
        .child(tool_button(
            "board-tool-zoom-out",
            "Zoom Out (-)",
            &assets::MINUS,
            false,
            true,
            theme,
            |s| s.zoom_active_board_by(0.8, None),
        ))
        .child(tool_text_button(
            "board-tool-zoom-reset",
            &format!("{zoom_pct}%"),
            "Fit All (F)",
            false,
            true,
            theme,
            |s| s.fit_active_board(),
        ))
        .child(tool_button(
            "board-tool-zoom-in",
            "Zoom In (+)",
            &assets::PLUS,
            false,
            true,
            theme,
            |s| s.zoom_active_board_by(1.25, None),
        ))
        .child(tool_text_button(
            "board-tool-fit",
            "Fit",
            "Fit All Items (F)",
            false,
            has_visible,
            theme,
            |s| s.fit_active_board(),
        ))
        .child(toolbar_divider(theme))
        .child(tool_button(
            "board-tool-export",
            if state.board.is_exporting() {
                "Exporting Moodboard… (Click for Progress / Cancel)"
            } else {
                "Export Moodboard (PNG / PDF)"
            },
            &assets::EXPORT,
            state.board.export_menu_open || state.board.is_exporting(),
            has_visible || state.board.is_exporting(),
            theme,
            |s| {
                s.cancel_board_crop();
                let next = !s.board.export_menu_open;
                s.board.close_popovers();
                s.board.export_menu_open = next;
            },
        ))
        .child(tool_button(
            "board-tool-always-on-top",
            if pin_on {
                "Always on Top: On"
            } else {
                "Always on Top"
            },
            &PIN_TOP,
            pin_on,
            true,
            theme,
            |s| {
                let next = !s.prefs.always_on_top;
                s.set_always_on_top(next);
            },
        ))
        .child(crate::header_menus::window_opacity_slider(state, theme))
        .child(crate::header_menus::click_through_button(state, theme));

    row()
        .key("board-toolbar-wrap")
        .pin(Some(0.0), None, Some(0.0), Some(14.0))
        .center()
        .child(bar)
}

fn arrange_popover(
    state: &DesktopState,
    board: &Moodboard,
    locked_folders: &[FolderId],
    theme: &PhoenixTheme,
) -> El {
    let sel_count = board
        .items
        .iter()
        .filter(|it| {
            state.board.is_selected(&it.id) && !state.board_item_is_locked(it, locked_folders)
        })
        .count();
    let scope_label = if sel_count >= 2 {
        format!("Arrange {sel_count} Selected")
    } else {
        "Arrange All Visible".to_string()
    };

    let panel = col()
        .key("board-arrange-popover")
        .padding(10.0)
        .gap(8.0)
        .radius(12.0)
        .continuous_corners()
        .fill(if theme.dark {
            rgba(28, 30, 36, 0.96)
        } else {
            rgba(255, 255, 255, 0.96)
        })
        .backdrop_blur(18.0)
        .border(
            1.0,
            if theme.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(15, 23, 42, 0.12)
            },
        )
        .shadow(10.0, 28.0, rgba(0, 0, 0, 0.36))
        .child(
            text(scope_label)
                .font(TYPE_MICRO)
                .color(theme.text_secondary),
        )
        .child(
            row()
                .gap(4.0)
                .child(tool_text_button(
                    "board-align-left",
                    "Left",
                    "Align Left",
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.align_active_board_items(BoardAlign::Left);
                    },
                ))
                .child(tool_text_button(
                    "board-align-center-x",
                    "Center H",
                    "Align Horizontal Center",
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.align_active_board_items(BoardAlign::CenterX);
                    },
                ))
                .child(tool_text_button(
                    "board-align-right",
                    "Right",
                    "Align Right",
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.align_active_board_items(BoardAlign::Right);
                    },
                )),
        )
        .child(
            row()
                .gap(4.0)
                .child(tool_text_button(
                    "board-align-top",
                    "Top",
                    "Align Top",
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.align_active_board_items(BoardAlign::Top);
                    },
                ))
                .child(tool_text_button(
                    "board-align-center-y",
                    "Center V",
                    "Align Vertical Center",
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.align_active_board_items(BoardAlign::CenterY);
                    },
                ))
                .child(tool_text_button(
                    "board-align-bottom",
                    "Bottom",
                    "Align Bottom",
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.align_active_board_items(BoardAlign::Bottom);
                    },
                )),
        )
        .child(
            row()
                .gap(4.0)
                .child(tool_text_button(
                    "board-norm-width",
                    "Match W",
                    "Match Width",
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.normalize_active_board_items(BoardNormalize::MatchWidth);
                    },
                ))
                .child(tool_text_button(
                    "board-norm-height",
                    "Match H",
                    "Match Height",
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.normalize_active_board_items(BoardNormalize::MatchHeight);
                    },
                ))
                .child(tool_text_button(
                    "board-pack-grid",
                    "Pack Grid",
                    if sel_count >= 2 {
                        "Pack Selected Grid"
                    } else {
                        "Auto-Arrange Grid"
                    },
                    false,
                    true,
                    theme,
                    |s| {
                        s.board.arrange_menu_open = false;
                        s.auto_arrange_active_board();
                    },
                )),
        );

    row()
        .key("board-arrange-popover-wrap")
        .instant_changes()
        .pin(Some(0.0), None, Some(0.0), Some(60.0))
        .center()
        .child(panel)
}

const OPACITY_RAIL_WIDTH: f32 = 160.0;
const OPACITY_THUMB_SIZE: f32 = 12.0;

fn opacity_popover(
    state: &DesktopState,
    board: &Moodboard,
    locked_folders: &[FolderId],
    theme: &PhoenixTheme,
) -> El {
    let selected_items: Vec<&BoardItem> = board
        .items
        .iter()
        .filter(|it| {
            state.board.is_selected(&it.id) && !state.board_item_is_locked(it, locked_folders)
        })
        .collect();
    if selected_items.is_empty() {
        return el();
    }
    let sel_count = selected_items.len();
    let avg_opacity = (selected_items
        .iter()
        .map(|it| it.opacity.clamp(MIN_UI_OPACITY, 1.0))
        .sum::<f32>()
        / sel_count as f32)
        .clamp(MIN_UI_OPACITY, 1.0);
    let pct = (avg_opacity * 100.0).round() as u32;
    let frac = ((avg_opacity - MIN_UI_OPACITY) / (1.0 - MIN_UI_OPACITY)).clamp(0.0, 1.0);
    let thumb_x = (frac * (OPACITY_RAIL_WIDTH - OPACITY_THUMB_SIZE))
        .clamp(0.0, OPACITY_RAIL_WIDTH - OPACITY_THUMB_SIZE);
    let title = if sel_count > 1 {
        format!("Opacity ({sel_count} selected)")
    } else {
        "Card Opacity".to_string()
    };

    let rail = el()
        .key("board-opacity-slider")
        .w(OPACITY_RAIL_WIDTH)
        .h(20.0)
        .cursor(Cursor::Pointer)
        .instant_changes()
        .on_drag(|s: &mut DesktopState, drag: &mut Drag, _tx: &mut Tx| {
            if s.prefs.read_only_mode {
                return;
            }
            let x_to_opacity = |local_x: f32| -> f32 {
                let usable = (OPACITY_RAIL_WIDTH - OPACITY_THUMB_SIZE).max(1.0);
                let t = ((local_x - OPACITY_THUMB_SIZE * 0.5) / usable).clamp(0.0, 1.0);
                let raw = MIN_UI_OPACITY + t * (1.0 - MIN_UI_OPACITY);
                ((raw * 100.0).round() / 100.0).clamp(MIN_UI_OPACITY, 1.0)
            };
            match drag.phase {
                Phase::Down => {
                    let selected_ids = s.unlocked_selected_board_item_ids();
                    if selected_ids.is_empty() {
                        return;
                    }
                    let sel_set: HashSet<String> = selected_ids.into_iter().collect();
                    let next_op = x_to_opacity(drag.start_x);
                    if let Some(board) = s.active_board_mut() {
                        let before_snapshot = board.items.clone();
                        let items: HashMap<String, f32> = board
                            .items
                            .iter()
                            .filter(|it| sel_set.contains(&it.id))
                            .map(|it| (it.id.clone(), it.opacity))
                            .collect();
                        for it in board.items.iter_mut() {
                            if sel_set.contains(&it.id) {
                                it.opacity = next_op;
                            }
                        }
                        if !items.is_empty() {
                            s.board.drag = Some(BoardDrag::AdjustOpacity {
                                items,
                                before_snapshot,
                            });
                        }
                    }
                }
                Phase::Move => {
                    let next_op = x_to_opacity(drag.start_x + drag.dx);
                    let BoardUiState {
                        boards,
                        active_board_id,
                        drag: active_drag,
                        ..
                    } = &mut s.board;
                    if let Some(BoardDrag::AdjustOpacity { items, .. }) = active_drag
                        && let Some(active_id) = active_board_id.as_deref()
                        && let Some(board) = boards.iter_mut().find(|b| b.id == active_id)
                    {
                        for it in &mut board.items {
                            if items.contains_key(&it.id) {
                                it.opacity = next_op;
                            }
                        }
                    }
                }
                Phase::Up => {
                    if let Some(BoardDrag::AdjustOpacity {
                        items,
                        before_snapshot,
                    }) = s.board.drag.take()
                    {
                        if drag.cancelled() {
                            if let Some(board) = s.active_board_mut() {
                                for it in &mut board.items {
                                    if let Some(&start_op) = items.get(&it.id) {
                                        it.opacity = start_op;
                                    }
                                }
                            }
                        } else if let Some((board_id, after_snapshot)) =
                            s.active_board().map(|b| (b.id.clone(), b.items.clone()))
                            && before_snapshot != after_snapshot
                        {
                            let count = items.len();
                            s.record_board_items_undo(
                                if count == 1 {
                                    "Change card opacity"
                                } else {
                                    "Change cards opacity"
                                },
                                board_id,
                                before_snapshot,
                                after_snapshot,
                            );
                            s.mark_boards_dirty();
                        }
                    }
                }
            }
        })
        .child(
            el().absolute(0.0, 8.0)
                .w(OPACITY_RAIL_WIDTH)
                .h(4.0)
                .radius(2.0)
                .fill(theme.border),
        )
        .child(
            el().absolute(0.0, 8.0)
                .w((thumb_x + OPACITY_THUMB_SIZE * 0.5).clamp(4.0, OPACITY_RAIL_WIDTH))
                .h(4.0)
                .radius(2.0)
                .fill(theme.accent),
        )
        .child(
            el().absolute(thumb_x, 4.0)
                .size(OPACITY_THUMB_SIZE, OPACITY_THUMB_SIZE)
                .radius(OPACITY_THUMB_SIZE * 0.5)
                .fill(theme.accent)
                .border(1.5, rgba(255, 255, 255, 0.92)),
        );

    let panel = col()
        .key("board-opacity-popover")
        .padding(10.0)
        .gap(8.0)
        .radius(12.0)
        .continuous_corners()
        .fill(if theme.dark {
            rgba(28, 30, 36, 0.96)
        } else {
            rgba(255, 255, 255, 0.96)
        })
        .backdrop_blur(18.0)
        .border(
            1.0,
            if theme.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(15, 23, 42, 0.12)
            },
        )
        .shadow(10.0, 28.0, rgba(0, 0, 0, 0.36))
        .child(
            row()
                .w_full()
                .center_y()
                .child(text(title).font(TYPE_MICRO).color(theme.text_secondary))
                .child(el().grow(1.0))
                .child(
                    text(format!("{pct}%"))
                        .key("board-opacity-readout")
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.text_primary),
                ),
        )
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(tool_button(
                    "board-opacity-down",
                    "Decrease Opacity (-10%)",
                    &assets::MINUS,
                    false,
                    avg_opacity > MIN_UI_OPACITY + 0.005,
                    theme,
                    |s| {
                        s.step_selected_board_items_opacity(-0.10);
                    },
                ))
                .child(rail)
                .child(tool_button(
                    "board-opacity-up",
                    "Increase Opacity (+10%)",
                    &assets::PLUS,
                    false,
                    avg_opacity < 0.995,
                    theme,
                    |s| {
                        s.step_selected_board_items_opacity(0.10);
                    },
                )),
        )
        .child(
            row()
                .gap(4.0)
                .child(tool_text_button(
                    "board-opacity-10",
                    "10%",
                    "Set Opacity to 10%",
                    (avg_opacity - 0.10).abs() <= 0.02,
                    true,
                    theme,
                    |s| {
                        s.set_selected_board_items_opacity(0.10);
                    },
                ))
                .child(tool_text_button(
                    "board-opacity-25",
                    "25%",
                    "Set Opacity to 25%",
                    (avg_opacity - 0.25).abs() <= 0.02,
                    true,
                    theme,
                    |s| {
                        s.set_selected_board_items_opacity(0.25);
                    },
                ))
                .child(tool_text_button(
                    "board-opacity-50",
                    "50%",
                    "Set Opacity to 50%",
                    (avg_opacity - 0.50).abs() <= 0.02,
                    true,
                    theme,
                    |s| {
                        s.set_selected_board_items_opacity(0.50);
                    },
                ))
                .child(tool_text_button(
                    "board-opacity-75",
                    "75%",
                    "Set Opacity to 75%",
                    (avg_opacity - 0.75).abs() <= 0.02,
                    true,
                    theme,
                    |s| {
                        s.set_selected_board_items_opacity(0.75);
                    },
                ))
                .child(tool_text_button(
                    "board-opacity-100",
                    "100%",
                    "Set Opacity to 100%",
                    (avg_opacity - 1.0).abs() <= 0.02,
                    true,
                    theme,
                    |s| {
                        s.set_selected_board_items_opacity(1.0);
                    },
                )),
        );

    row()
        .key("board-opacity-popover-wrap")
        .instant_changes()
        .pin(Some(0.0), None, Some(0.0), Some(60.0))
        .center()
        .child(panel)
}

fn export_popover(
    state: &DesktopState,
    board: &Moodboard,
    locked_folders: &[FolderId],
    theme: &PhoenixTheme,
) -> El {
    let visible_count = board
        .items
        .iter()
        .filter(|it| !state.board_item_is_locked(it, locked_folders))
        .count();
    let export_status = state.board.export_status_chip();
    let exporting = export_status.is_some();
    let subtitle = if let Some((status_line, _)) = &export_status {
        status_line.clone()
    } else if visible_count == 1 {
        "Export 1 visible item".to_string()
    } else {
        format!("Export {visible_count} visible items")
    };

    let mut panel = col()
        .key("board-export-popover")
        .padding(10.0)
        .gap(8.0)
        .radius(12.0)
        .continuous_corners()
        .fill(if theme.dark {
            rgba(28, 30, 36, 0.96)
        } else {
            rgba(255, 255, 255, 0.96)
        })
        .backdrop_blur(18.0)
        .border(
            1.0,
            if theme.dark {
                rgba(255, 255, 255, 0.14)
            } else {
                rgba(15, 23, 42, 0.12)
            },
        )
        .shadow(10.0, 28.0, rgba(0, 0, 0, 0.36))
        .child(
            text(subtitle)
                .key("board-export-status")
                .font(TYPE_MICRO)
                .color(theme.text_secondary),
        )
        .child(
            row()
                .gap(6.0)
                .child(tool_text_button_tx(
                    "board-export-png",
                    "Export PNG…",
                    "Export Moodboard as PNG",
                    visible_count > 0 && !exporting,
                    theme,
                    |s, tx| {
                        s.begin_export_active_board(BoardExportFormat::Png, tx);
                    },
                ))
                .child(tool_text_button_tx(
                    "board-export-pdf",
                    "Export PDF…",
                    "Export Moodboard as PDF",
                    visible_count > 0 && !exporting,
                    theme,
                    |s, tx| {
                        s.begin_export_active_board(BoardExportFormat::Pdf, tx);
                    },
                )),
        );

    if let Some((_, cancelling)) = export_status {
        panel = panel.child(tool_text_button(
            "board-export-cancel",
            if cancelling {
                "Stopping…"
            } else {
                "Cancel Export"
            },
            if cancelling {
                "Stopping moodboard export"
            } else {
                "Cancel the running moodboard export"
            },
            false,
            !cancelling,
            theme,
            |s| s.request_cancel_board_export(),
        ));
    }

    row()
        .key("board-export-popover-wrap")
        .instant_changes()
        .pin(Some(0.0), None, Some(0.0), Some(60.0))
        .center()
        .child(panel)
}

fn tool_text_button_tx(
    key: &'static str,
    label: &str,
    tooltip: &str,
    enabled: bool,
    theme: &PhoenixTheme,
    on_press: fn(&mut DesktopState, &mut Tx),
) -> El {
    let mut btn = el()
        .key(key)
        .h(28.0)
        .px(10.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .center()
        .role("button")
        .label(tooltip.to_string())
        .help(tooltip.to_string())
        .opacity(if enabled { 1.0 } else { 0.35 })
        .fill(Color::TRANSPARENT)
        .border(1.0, theme.border)
        .child(
            text(label.to_string())
                .font(TYPE_CONTROL_MEDIUM)
                .color(theme.text_primary),
        );
    if enabled {
        btn = btn
            .hover_fill(theme.hover)
            .press_scale(0.95)
            .on_press_tx(on_press);
    }
    btn
}

fn toolbar_divider(theme: &PhoenixTheme) -> El {
    el().w(1.0).h(18.0).mx(2.0).fill(theme.border)
}

fn tool_button(
    key: &'static str,
    tooltip: &str,
    glyph: &'static rune::Icon,
    active: bool,
    enabled: bool,
    theme: &PhoenixTheme,
    on_press: fn(&mut DesktopState),
) -> El {
    let mut btn = el()
        .key(key)
        .size(28.0, 28.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .center()
        .role("button")
        .label(tooltip.to_string())
        .help(tooltip.to_string())
        .checked(active)
        .opacity(if enabled { 1.0 } else { 0.35 })
        .fill(if active {
            theme.accent.alpha(0.20)
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if active {
                theme.accent.alpha(0.55)
            } else {
                Color::TRANSPARENT
            },
        )
        .child(icon(glyph, 14.0).color(if active {
            theme.accent
        } else {
            theme.text_primary
        }));
    if enabled {
        btn = btn
            .hover_fill(if active {
                theme.accent.alpha(0.28)
            } else {
                theme.hover
            })
            .press_scale(0.95)
            .on_press(on_press);
    }
    btn
}

fn tool_text_button(
    key: &'static str,
    label: &str,
    tooltip: &str,
    active: bool,
    enabled: bool,
    theme: &PhoenixTheme,
    on_press: fn(&mut DesktopState),
) -> El {
    let mut btn = el()
        .key(key)
        .h(28.0)
        .px(8.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .center()
        .role("button")
        .label(tooltip.to_string())
        .help(tooltip.to_string())
        .checked(active)
        .opacity(if enabled { 1.0 } else { 0.35 })
        .fill(if active {
            theme.accent.alpha(0.20)
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if active {
                theme.accent.alpha(0.55)
            } else {
                Color::TRANSPARENT
            },
        )
        .child(
            text(label.to_string())
                .font(TYPE_CONTROL_MEDIUM)
                .color(if active {
                    theme.accent
                } else {
                    theme.text_primary
                }),
        );
    if enabled {
        btn = btn
            .hover_fill(if active {
                theme.accent.alpha(0.28)
            } else {
                theme.hover
            })
            .press_scale(0.95)
            .on_press(on_press);
    }
    btn
}

fn empty_board_hint(board: &Moodboard, theme: &PhoenixTheme) -> El {
    col()
        .key("board-empty-hint")
        .w_full()
        .h_full()
        .center()
        .gap(8.0)
        .child(
            text(format!("“{}” is empty", board.name))
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary),
        )
        .child(
            text("Right-click items in the Grid or Viewer and choose Add to Board…")
                .font(TYPE_META)
                .color(theme.text_secondary),
        )
}

fn empty_no_board_view(theme: &PhoenixTheme) -> El {
    col()
        .key("board-none")
        .w_full()
        .grow(1.0)
        .center()
        .gap(10.0)
        .child(
            text("No moodboard selected")
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary),
        )
        .child(
            el().key("board-create-first")
                .h(32.0)
                .px(14.0)
                .radius(ui::RADIUS_CONTROL)
                .center()
                .role("button")
                .fill(theme.accent)
                .on_press(|s: &mut DesktopState| {
                    let ids = s.selection_ids();
                    s.open_create_board(ids);
                })
                .child(
                    text("New Moodboard")
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(rgba(255, 255, 255, 0.96)),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::board::load_boards;

    fn item(id: &str, x: f32, y: f32, w: f32, h: f32, z: i32) -> BoardItem {
        BoardItem {
            id: id.to_string(),
            item_id: format!("EAGLE_{id}"),
            x,
            y,
            width: w,
            height: h,
            z_index: z,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        }
    }

    #[test]
    fn focal_zoom_keeps_world_point_under_cursor_fixed() {
        let (vx, vy, z) = (-50.0, 25.0, 1.25);
        let cursor = (320.0, 180.0);
        let before = screen_to_world(cursor.0, cursor.1, vx, vy, z);
        let (nvx, nvy, nz) = focal_zoom(vx, vy, z, 2.0, cursor);
        let after = screen_to_world(cursor.0, cursor.1, nvx, nvy, nz);
        assert!((nz - 2.5).abs() < 1e-4);
        assert!((before.0 - after.0).abs() < 1e-3, "{before:?} vs {after:?}");
        assert!((before.1 - after.1).abs() < 1e-3, "{before:?} vs {after:?}");
    }

    #[test]
    fn hit_test_respects_z_order_and_rotation() {
        let mut a = item("a", 0.0, 0.0, 100.0, 100.0, 1);
        let b = item("b", 50.0, 50.0, 100.0, 100.0, 5);
        assert_eq!(hit_test_item(&[a.clone(), b.clone()], 75.0, 75.0), Some(1));
        assert_eq!(hit_test_item(&[a.clone(), b.clone()], 10.0, 10.0), Some(0));
        assert_eq!(hit_test_item(&[a.clone(), b], 250.0, 250.0), None);

        // Rotate `a` (200x40 centered at 100, 20) by 90 deg: now spans x in [80..120], y in [-80..120].
        a.width = 200.0;
        a.height = 40.0;
        a.rotation_deg = 90.0;
        assert_eq!(hit_test_item(&[a.clone()], 100.0, 100.0), Some(0));
        assert_eq!(hit_test_item(&[a], 10.0, 20.0), None);
    }

    #[test]
    fn corner_resize_anchors_opposite_corner_and_preserves_aspect() {
        let orig = (100.0, 100.0, 200.0, 100.0);
        let (x, y, w, h) = apply_corner_resize(orig, ResizeCorner::Se, 100.0, 20.0, true);
        assert!((x - 100.0).abs() < 1e-3);
        assert!((y - 100.0).abs() < 1e-3);
        assert!((w - 300.0).abs() < 1e-3);
        assert!((h - 150.0).abs() < 1e-3);

        // Dragging NW corner anchors SE corner at (300, 200).
        let (x2, y2, w2, h2) = apply_corner_resize(orig, ResizeCorner::Nw, -100.0, -50.0, true);
        assert!(((x2 + w2) - 300.0).abs() < 1e-3);
        assert!(((y2 + h2) - 200.0).abs() < 1e-3);
        assert!((w2 - 300.0).abs() < 1e-3);
        assert!((h2 - 150.0).abs() < 1e-3);
    }

    #[test]
    fn auto_arrange_grid_packs_non_overlapping_rows_and_fits_viewport() {
        let mut items = vec![
            item("1", 500.0, -300.0, 400.0, 200.0, 10),
            item("2", -200.0, 100.0, 200.0, 400.0, 2),
            item("3", 0.0, 0.0, 300.0, 300.0, 5),
            item("4", 10.0, 10.0, 600.0, 300.0, 1),
        ];
        auto_arrange_grid(&mut items, 200.0, 20.0);
        // 4 items -> 2 columns x 2 rows.
        assert!((items[0].x - 0.0).abs() < 1e-3);
        assert!((items[0].width - 400.0).abs() < 1e-3);
        assert!((items[1].x - 420.0).abs() < 1e-3);
        assert!((items[1].width - 100.0).abs() < 1e-3);
        assert!((items[2].y - 220.0).abs() < 1e-3);
        assert_eq!(
            items.iter().map(|i| i.z_index).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );

        let (vx, vy, zoom) = fit_all_viewport(&items, 1000.0, 800.0, 40.0);
        assert!(zoom > 0.0 && zoom <= 4.0);
        for it in &items {
            let (sx0, sy0) = world_to_screen(it.x, it.y, vx, vy, zoom);
            let (sx1, sy1) = world_to_screen(it.x + it.width, it.y + it.height, vx, vy, zoom);
            assert!(sx0 >= 39.0 && sx1 <= 961.0, "x: {sx0}..{sx1}");
            assert!(sy0 >= 39.0 && sy1 <= 761.0, "y: {sy0}..{sy1}");
        }
    }

    #[test]
    fn board_history_preserves_later_additions_and_concurrent_edits() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_owned());
        let id = state.create_board(None, &[ItemId(1)]).unwrap();
        let first = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(first);
        assert!(state.toggle_selected_board_item_flip_h());
        assert!(state.undo_last_edit());
        assert!(state.redo_last_edit());
        assert_eq!(state.add_items_to_board(&id, &[ItemId(2)]), 1);
        assert!(state.undo_last_edit());
        assert!(state.active_board().unwrap().items[0].flip_h);
        assert!(state.redo_last_edit());
        let mut remote = state.active_board().unwrap().clone();
        remote.items[0].note = Some("edited on phone".into());
        upsert_board(dir.path(), remote.clone()).unwrap();
        assert!(!state.undo_last_edit());
        assert!(state.flush_dirty_boards_save());
        assert_eq!(load_boards(dir.path()).unwrap(), [remote]);
    }

    #[test]
    fn desktop_board_crud_merge_and_read_only_and_z_order_normalization() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let id = state
            .create_board(Some("Lighting Refs".into()), &[ItemId(1), ItemId(2)])
            .expect("created");
        assert_eq!(state.active_view, ActiveView::Board);
        assert_eq!(state.active_board().unwrap().items.len(), 2);

        // External process (e.g. phoenixd) adds Board B on disk.
        let daemon_board = Moodboard::new("daemon-b", "Daemon Board", 1_700_000_000_000);
        upsert_board(dir.path(), daemon_board).expect("daemon write");

        // Clean flush must NOT clobber daemon's board.
        assert!(state.flush_dirty_boards_save());
        assert_eq!(load_boards(dir.path()).unwrap().len(), 2);

        // Editing Board A on Desktop merges per-board and preserves Board B!
        let first_bi = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(first_bi.clone());
        assert!(state.toggle_selected_board_item_flip_h());
        assert!(state.toggle_selected_board_item_grayscale());
        assert!(state.flush_dirty_boards_save());

        let reloaded = load_boards(dir.path()).expect("reload boards.json");
        assert_eq!(reloaded.len(), 2);
        assert!(reloaded.iter().any(|b| b.id == "daemon-b"));
        let a_disk = reloaded.iter().find(|b| b.id == id).unwrap();
        assert!(a_disk.items[0].flip_h);
        assert!(a_disk.items[0].grayscale);

        // Extreme z_index values normalize cleanly without overflow.
        {
            let b = state.active_board_mut().unwrap();
            b.items[0].z_index = i32::MIN;
            b.items[1].z_index = i32::MAX;
        }
        upsert_board(dir.path(), state.active_board().unwrap().clone()).unwrap();
        assert!(state.bring_selected_board_items_to_front());
        let zs: Vec<i32> = state
            .active_board()
            .unwrap()
            .items
            .iter()
            .map(|i| i.z_index)
            .collect();
        assert_eq!(zs, vec![2, 1]);

        // Read-Only Mode blocks reordering and mutations.
        state.prefs.read_only_mode = true;
        assert!(!state.bring_selected_board_items_to_front());
        assert!(state.create_board(Some("Blocked".into()), &[]).is_none());
        assert!(!state.delete_board(&id));
        state.prefs.read_only_mode = false;

        assert!(state.remove_selected_board_item());
        assert!(state.flush_dirty_boards_save());
        assert_eq!(
            load_boards(dir.path())
                .unwrap()
                .iter()
                .find(|b| b.id == id)
                .unwrap()
                .items
                .len(),
            1
        );

        assert!(state.delete_board(&id));
        let remaining = load_boards(dir.path()).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "daemon-b");
    }

    #[test]
    fn board_canvas_renders_and_toolbar_toggles_work_in_rune() {
        use rune::{Env, Runtime};

        let mut state = DesktopState::default();
        let id = state
            .create_board(Some("Reference Sheet".into()), &[ItemId(1), ItemId(2)])
            .expect("board");
        let first_item_id = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(first_item_id.clone());

        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        assert!(rt.presented("board-canvas").is_some());
        assert!(rt.presented("board-toolbar").is_some());
        assert!(
            rt.presented(&format!("board-item-{first_item_id}"))
                .is_some()
        );
        assert!(
            rt.presented(&format!("board-handle-{first_item_id}-se"))
                .is_some()
        );

        let click = |rt: &mut Runtime<DesktopState>, key: &str| {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
        };

        click(&mut rt, "board-tool-flip");
        assert!(rt.state.active_board().unwrap().items[0].flip_h);

        click(&mut rt, "board-tool-grayscale");
        assert!(rt.state.active_board().unwrap().items[0].grayscale);

        click(&mut rt, "board-tool-rotate");
        assert!((rt.state.active_board().unwrap().items[0].rotation_deg - 90.0).abs() < 1e-3);

        click(&mut rt, "board-tool-always-on-top");
        assert!(rt.state.prefs.always_on_top);
        click(&mut rt, "board-tool-always-on-top");
        assert!(!rt.state.prefs.always_on_top);

        assert!(rt.presented("board-tool-window-opacity-rail").is_some());
        assert!(rt.presented("board-tool-click-through").is_some());

        // Dragging the opacity rail to its left edge clamps at 20%.
        let rail = rt
            .presented("board-tool-window-opacity-rail")
            .expect("opacity rail")
            .0;
        let rail_y = rail[1] + rail[3] / 2.0;
        rt.pointer_down(rail[0] + 1.0, rail_y);
        rt.pointer_up(rail[0] + 1.0, rail_y);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.prefs.window_opacity < 0.35 && rt.state.prefs.window_opacity >= 0.2,
            "opacity rail drag lowered opacity to {}",
            rt.state.prefs.window_opacity
        );

        // Without a live tray, clicking click-through refuses safely; with a live tray + window it
        // toggles on and explains how to exit via the system tray.
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        crate::tray_app::set_tray_live_for_test(Some(false));
        click(&mut rt, "board-tool-click-through");
        assert!(!rt.state.click_through);
        crate::tray_app::set_tray_live_for_test(Some(true));
        click(&mut rt, "board-tool-click-through");
        assert!(rt.state.click_through);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("system tray"))
        );
        click(&mut rt, "board-tool-click-through");
        assert!(!rt.state.click_through);
        crate::tray_app::set_tray_live_for_test(None);
        crate::window_pin::set_apply_override_for_test(None);

        click(&mut rt, "board-tool-arrange");
        assert!((rt.state.active_board().unwrap().items[0].rotation_deg - 0.0).abs() < 1e-3);

        click(&mut rt, "board-tool-remove");
        assert_eq!(rt.state.active_board().unwrap().items.len(), 1);
        assert_eq!(rt.state.active_board().unwrap().id, id);
    }

    #[test]
    fn locked_folder_items_are_hidden_and_untouched_by_auto_arrange_and_selection_ops() {
        use phoenix_core::{ContentRating, Folder, MediaKind};
        use phoenix_protocol::ItemSummary;
        use rune::{Env, Runtime};

        let mut state = DesktopState {
            folders: vec![
                Folder {
                    id: FolderId(1),
                    eagle_id: None,
                    parent_id: None,
                    name: "Public".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 1,
                    eagle_extra_json: None,
                },
                Folder {
                    id: FolderId(2),
                    eagle_id: None,
                    parent_id: None,
                    name: "Vault".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 1,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 1,
                    eagle_extra_json: Some(r#"{"password":"vault-hash"}"#.into()),
                },
            ],
            ..DesktopState::default()
        };
        let summary = |id: u32, folder: FolderId| ItemSummary {
            id: ItemId(id),
            name: format!("item-{id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 200,
            height: 200,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: false,
            folders: vec![folder],
            thumbhash: None,
            palettes: Vec::new(),
        };
        state.set_window_items(vec![summary(1, FolderId(1)), summary(2, FolderId(2))]);
        let mut board = Moodboard::new("b-lock", "Mixed", 0);
        board.items = vec![
            BoardItem {
                id: "bi-pub".into(),
                item_id: "1".into(),
                x: 500.0,
                y: 400.0,
                width: 200.0,
                height: 200.0,
                z_index: 1,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "bi-vlt".into(),
                item_id: "2".into(),
                x: 9999.0,
                y: 8888.0,
                width: 200.0,
                height: 200.0,
                z_index: 2,
                flip_h: false,
                grayscale: false,
                rotation_deg: 45.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
        ];
        state.board.boards = vec![board];
        state.open_board("b-lock");
        assert_eq!(state.visible_board_item_count(), 1);

        // Selection mutations against a locked item must fail and clear selection.
        state.board.select_single("bi-vlt".into());
        assert!(!state.toggle_selected_board_item_flip_h());
        assert!(!state.board.has_selection());
        state.board.select_single("bi-vlt".into());
        assert!(!state.remove_selected_board_item());
        assert_eq!(state.active_board().unwrap().items.len(), 2);

        // Auto-arrange rearranges ONLY visible items and leaves locked item untouched.
        assert!(state.auto_arrange_active_board());
        let b = state.active_board().unwrap();
        assert!((b.items[0].x - 0.0).abs() < 1e-3);
        assert!((b.items[1].x - 9999.0).abs() < 1e-3);
        assert!((b.items[1].rotation_deg - 45.0).abs() < 1e-3);

        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1000.0, 700.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("board-item-bi-pub").is_some());
        assert!(
            rt.presented("board-item-bi-vlt").is_none(),
            "locked folder item must never render on the board"
        );

        assert!(rt.state.try_unlock_folder(FolderId(2), "vault-hash"));
        assert_eq!(rt.state.visible_board_item_count(), 2);
        // Fit all so the unlocked item at (9999, 8888) enters the culled canvas viewport.
        rt.state.fit_active_board();
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("board-item-bi-vlt").is_some());
    }

    #[test]
    fn opening_a_board_leaves_the_tag_group_filter() {
        let mut state = DesktopState::default();
        state.board.boards = vec![Moodboard::new("b-1", "Board", 1)];
        state.active_tag_group = Some(phoenix_core::TagGroupId(3));
        state.open_board("b-1");
        assert_eq!(state.active_view, ActiveView::Board);
        assert_eq!(state.active_tag_group, None);
    }

    #[test]
    fn moodboard_meta_cache_is_lazy_on_grid_refreshes_and_purges_on_mutations_and_locks() {
        use phoenix_core::board::upsert_board;
        use phoenix_core::{Folder, FolderId};
        use std::sync::Arc;

        let (lib, dir) = crate::library::tests::seeded_library("moodboard-lazy");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            folders: boot.folders,
            folder_meta: boot.folder_meta,
            total_items: boot.total_items,
            ..DesktopState::default()
        };

        // Create two boards referencing different items persisted in `<data_dir>/boards.json`.
        let data_dir = state.boards_data_dir().expect("boards data dir");
        let mut board_a = Moodboard::new("b-a", "Board A", 1);
        board_a.items.push(BoardItem {
            id: "bi-a1".into(),
            item_id: "1".into(),
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        let mut board_b = Moodboard::new("b-b", "Board B", 2);
        board_b.items.push(BoardItem {
            id: "bi-b1".into(),
            item_id: "2".into(),
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        upsert_board(&data_dir, board_a).expect("save board A");
        upsert_board(&data_dir, board_b).expect("save board B");

        // 1. Loading boards while on Grid view MUST NOT query SQLite for moodboard metadata.
        state.active_view = ActiveView::AllItems;
        state.load_boards_from_library();
        assert_eq!(state.board.boards.len(), 2);
        assert_eq!(
            state.board.meta_query_count, 0,
            "loading boards on Grid view must not eagerly query SQLite"
        );
        assert!(state.board.item_meta_cache.is_empty());

        // 2. Read-only grid refreshes (search, sort, filter, folder click) MUST NOT query SQLite
        // for moodboard metadata.
        state.search_query = "item1".into();
        state.refresh_live_query();
        state.search_query.clear();
        state.sort_dir = phoenix_core::SortDir::Asc;
        state.refresh_live_query();
        state.active_folder = Some(FolderId(1));
        state.active_view = ActiveView::SetDetail;
        state.refresh_live_query();
        assert_eq!(
            state.board.meta_query_count, 0,
            "read-only refresh_live_query calls on Grid view must not query moodboard metadata"
        );

        // 3. Opening Board A hydrates ONLY Board A's items (1 SQLite batch query).
        state.open_board("b-a");
        assert_eq!(state.active_view, ActiveView::Board);
        assert_eq!(state.board.meta_query_count, 1);
        assert!(state.board.item_meta_cache.contains_key("1"));
        assert!(
            !state.board.item_meta_cache.contains_key("2"),
            "opening Board A must not hydrate closed Board B's items"
        );

        // 4. Switching back to Grid and doing read-only refreshes MUST NOT clear or re-query
        // Board A's metadata, and reopening Board A reuses the warm cache with 0 new queries.
        state.active_view = ActiveView::AllItems;
        state.search_query = "item2".into();
        state.refresh_live_query();
        state.search_query.clear();
        state.refresh_live_query();
        assert_eq!(state.board.meta_query_count, 1);
        assert!(
            state.board.item_meta_cache.contains_key("1"),
            "read-only grid refresh must not clear moodboard metadata cache"
        );
        state.open_board("b-a");
        assert_eq!(
            state.board.meta_query_count, 1,
            "reopening unchanged Board A should hit warm cache without re-querying SQLite"
        );

        // 5. While on Grid view, a real library mutation (touch_folder_tree / refresh_counts)
        // purges cached entries immediately WITHOUT querying SQLite until a board is opened.
        state.active_view = ActiveView::AllItems;
        state.touch_folder_tree();
        assert!(
            state.board.item_meta_cache.is_empty(),
            "mutation must clear stale moodboard metadata immediately"
        );
        assert_eq!(
            state.board.meta_query_count, 1,
            "mutation on Grid view must defer moodboard SQLite hydration until Board view opens"
        );
        state.open_board("b-a");
        assert_eq!(
            state.board.meta_query_count, 2,
            "opening Board A after a mutation must re-hydrate fresh metadata"
        );

        // 6. App lock immediately purges moodboard metadata from memory so locked items never
        // linger in RAM.
        state.engage_lock_for_tests();
        assert!(
            state.board.item_meta_cache.is_empty(),
            "app lock must immediately purge cached moodboard metadata"
        );
        state.lock.locked = false;

        // 7. Folder relock while on Grid view purges immediately without querying SQLite; while
        // on Board view it re-hydrates the active board cleanly.
        state.folders.push(Folder {
            id: FolderId(99),
            eagle_id: None,
            parent_id: None,
            name: "Vault".into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 99,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: Some(r#"{"password":"vault-pw"}"#.into()),
        });
        state.touch_folder_tree();
        assert!(state.try_unlock_folder(FolderId(99), "vault-pw"));
        state.open_board("b-a");
        let queries_before_relock = state.board.meta_query_count;
        state.active_view = ActiveView::AllItems;
        state.lock_folder_again(FolderId(99));
        assert!(
            state.board.item_meta_cache.is_empty(),
            "folder relock must immediately purge moodboard metadata"
        );
        assert_eq!(
            state.board.meta_query_count, queries_before_relock,
            "folder relock on Grid view must not re-query moodboard metadata"
        );

        // 8. Item renames (`Edit::Name` and `exec_names`) invalidate cached moodboard item
        // metadata immediately on Board view and lazily (0 SQLite queries) on Grid view.
        state.open_board("b-a");
        assert_eq!(
            state
                .board
                .item_meta_cache
                .get("1")
                .map(|m| m.name.as_str()),
            Some("item1")
        );
        state.active_view = ActiveView::AllItems;
        let queries_before_rename = state.board.meta_query_count;
        assert!(state.exec_edit(&crate::undo::Edit::Name(ItemId(1), "Renamed One".into())));
        assert!(
            state.board.item_meta_cache.is_empty(),
            "Edit::Name must invalidate stale moodboard item metadata"
        );
        assert_eq!(
            state.board.meta_query_count, queries_before_rename,
            "Edit::Name on Grid view must defer hydration until Board view opens"
        );
        state.open_board("b-a");
        assert_eq!(
            state
                .board
                .item_meta_cache
                .get("1")
                .map(|m| m.name.as_str()),
            Some("Renamed One"),
            "opening Board A after Edit::Name must reflect the renamed item"
        );
        assert_eq!(state.board.meta_query_count, queries_before_rename + 1);

        // Batch rename (`exec_names`) also invalidates cached metadata when `written > 0`.
        let batch_pairs = [(ItemId(1), "Batch Renamed One".to_string())];
        let _ = state.exec_names(&batch_pairs, |lib| {
            let res = lib.set_name(ItemId(1), "Batch Renamed One");
            (usize::from(res.is_ok()), res)
        });
        assert_eq!(
            state
                .board
                .item_meta_cache
                .get("1")
                .map(|m| m.name.as_str()),
            Some("Batch Renamed One"),
            "exec_names on open Board view must refresh renamed item metadata"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn closed_board_sidebar_counts_reflect_public_items_with_locked_folders_and_stay_lazy() {
        use phoenix_core::FolderId;
        use phoenix_core::board::upsert_board;
        use std::sync::Arc;

        let (lib, dir) = crate::library::tests::seeded_library("moodboard-locked-counts");
        // In `seeded_library`: Folder 1 (Root) contains item 1 (`EAGLE00000001`);
        // Folder 2 (A) is ancestor of Folder 3 (B) which contains item 2 (`EAGLE00000002`).
        // Protecting Folder 2 locks Folder 2 and descendant Folder 3 while Folder 1 stays public.
        {
            let db = phoenix_db::PhoenixDb::open(dir.join("phoenix.db")).expect("open seeded db");
            db.conn()
                .execute(
                    "UPDATE folders SET eagle_extra_json = '{\"password\":\"vault-secret\"}' WHERE id = 2",
                    [],
                )
                .expect("protect folder 2");
        }
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            folders: boot.folders,
            folder_meta: boot.folder_meta,
            total_items: boot.total_items,
            ..DesktopState::default()
        };
        state.touch_folder_tree();
        assert!(state.is_folder_locked(FolderId(2)));
        assert!(state.is_folder_locked(FolderId(3)));
        assert!(!state.is_folder_locked(FolderId(1)));

        let pub_id: u32 = 1;
        let data_dir = state.boards_data_dir().expect("boards data dir");
        let mut closed_board = Moodboard::new("b-closed", "Closed Mixed", 1);
        closed_board.items.push(BoardItem {
            id: "bi-pub".into(),
            item_id: "EAGLE00000001".into(),
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        closed_board.items.push(BoardItem {
            id: "bi-locked".into(),
            item_id: "2".into(),
            x: 240.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            z_index: 2,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        upsert_board(&data_dir, closed_board).expect("save closed board");

        // 1. Load boards while on Grid view: closed board's sidebar count MUST be 1 (not 0!),
        // hiding the locked item without hydrating `item_meta_cache` or probing disk.
        state.active_view = ActiveView::AllItems;
        state.load_boards_from_library();
        assert_eq!(state.board.meta_query_count, 0);
        assert!(state.board.item_meta_cache.is_empty());
        assert_eq!(
            state.visible_items_in_board(&state.board.boards[0]),
            1,
            "closed board must report exact public-item count when locked folders exist"
        );

        // 2. Read-only grid refreshes MUST NOT re-query either `item_meta_cache` or
        // `visible_count_cache`.
        let count_queries_before = state.board.count_query_count;
        state.search_query = "item".into();
        state.refresh_live_query();
        state.search_query.clear();
        state.refresh_live_query();
        assert_eq!(state.board.meta_query_count, 0);
        assert_eq!(
            state.board.count_query_count, count_queries_before,
            "read-only refresh_live_query must not re-query board visible counts"
        );
        assert_eq!(state.visible_items_in_board(&state.board.boards[0]), 1);

        // 3. Unlocking Folder 2 updates the closed board's sidebar count to 2; relocking returns
        // it to 1, still without hydrating `item_meta_cache`.
        assert!(state.try_unlock_folder(FolderId(2), "vault-secret"));
        assert_eq!(state.visible_items_in_board(&state.board.boards[0]), 2);
        assert_eq!(state.board.meta_query_count, 0);
        state.lock_folder_again(FolderId(2));
        assert_eq!(state.visible_items_in_board(&state.board.boards[0]), 1);
        assert_eq!(state.board.meta_query_count, 0);

        // 4. Error paths in `add_items_to_board` and `create_board` (unwritable data dir) MUST
        // NOT pollute `item_meta_cache` with closed-board or locked-item metadata.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").expect("write blocker");
        state.board.data_dir_override = Some(blocker);
        assert_eq!(state.add_items_to_board("b-closed", &[ItemId(pub_id)]), 0);
        assert!(
            state.board.item_meta_cache.is_empty(),
            "failed add_items_to_board must not leave closed-board metadata in item_meta_cache"
        );
        assert!(
            state
                .create_board(Some("FailBoard".into()), &[ItemId(pub_id)])
                .is_none()
        );
        assert!(
            state.board.item_meta_cache.is_empty(),
            "failed create_board must not leave metadata in item_meta_cache"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn viewport_culling_handles_visible_offscreen_margin_zoom_pan_and_rotation() {
        // Canvas 1000x600 at vx=100, vy=50, zoom=2.0 -> visible world is [100..600, 50..350].
        // Margin 160pt at zoom=2.0 -> 80 world units -> [20..680, -30..430].
        let vp = visible_world_viewport(100.0, 50.0, 2.0, 1000.0, 600.0, 160.0);
        assert!((vp.min_x - 20.0).abs() < 1e-3);
        assert!((vp.min_y - (-30.0)).abs() < 1e-3);
        assert!((vp.max_x - 680.0).abs() < 1e-3);
        assert!((vp.max_y - 430.0).abs() < 1e-3);

        // Inside visible rect.
        let inside = item("in", 200.0, 120.0, 100.0, 100.0, 1);
        assert!(board_item_intersects_viewport(&inside, vp));

        // Outside strict viewport (600) but within prefetch margin (680).
        let in_margin = item("margin", 640.0, 120.0, 80.0, 80.0, 2);
        assert!(board_item_intersects_viewport(&in_margin, vp));

        // Strictly outside margin.
        let outside = item("out", 700.0, 120.0, 80.0, 80.0, 3);
        assert!(!board_item_intersects_viewport(&outside, vp));

        // Tall narrow card rotated 90° reaches horizontally into the viewport margin.
        let mut rotated = item("rot", 695.0, 100.0, 20.0, 120.0, 4);
        assert!(!board_item_intersects_viewport(&rotated, vp));
        rotated.rotation_deg = 90.0;
        // Center is (705, 160); rotated 90°, half-width becomes 60 -> min_x = 645 <= 680.
        assert!(board_item_intersects_viewport(&rotated, vp));

        // Zooming out to 0.5 expands world viewport to [-220..2420, -270..1570], pulling `outside` in.
        let zoomed_out = visible_world_viewport(100.0, 50.0, 0.5, 1000.0, 600.0, 160.0);
        assert!(board_item_intersects_viewport(&outside, zoomed_out));

        // Panning right to vx=650 shifts viewport to [570..1230], dropping `inside` (max_x=300) and
        // bringing `outside` (700..780) into view.
        let panned = visible_world_viewport(650.0, 50.0, 2.0, 1000.0, 600.0, 160.0);
        assert!(!board_item_intersects_viewport(&inside, panned));
        assert!(board_item_intersects_viewport(&outside, panned));
    }

    #[test]
    fn board_canvas_culls_offscreen_cards_and_skips_offscreen_tile_decodes_while_keeping_selected()
    {
        use rune::{Env, Runtime};

        let dir = tempfile::tempdir().expect("tempdir");
        let vis_path = dir.path().join("visible_card.png");
        let off_path = dir.path().join("offscreen_card.png");
        let sel_off_path = dir.path().join("selected_offscreen_card.png");
        for (p, color) in [
            (&vis_path, [220u8, 40, 40, 255]),
            (&off_path, [40, 220, 40, 255]),
            (&sel_off_path, [40, 40, 220, 255]),
        ] {
            image::RgbaImage::from_pixel(16, 16, image::Rgba(color))
                .save(p)
                .unwrap();
        }
        assets::invalidate_cached_path(&vis_path);
        assets::invalidate_cached_path(&off_path);
        assets::invalidate_cached_path(&sel_off_path);

        let mut state = DesktopState::default();
        let mut board = Moodboard::new("b-cull", "Cull Test", 1);
        board.viewport_x = 0.0;
        board.viewport_y = 0.0;
        board.viewport_zoom = 1.0;
        board.items = vec![
            BoardItem {
                id: "bi-vis".into(),
                item_id: "1".into(),
                x: 100.0,
                y: 100.0,
                width: 200.0,
                height: 200.0,
                z_index: 1,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "bi-off".into(),
                item_id: "2".into(),
                x: 5000.0,
                y: 5000.0,
                width: 200.0,
                height: 200.0,
                z_index: 2,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "bi-sel-off".into(),
                item_id: "3".into(),
                x: 8000.0,
                y: 8000.0,
                width: 200.0,
                height: 200.0,
                z_index: 3,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
        ];
        state.board.boards = vec![board];
        state.board.active_board_id = Some("b-cull".into());
        state.active_view = ActiveView::Board;
        state.board.select_single("bi-sel-off".into());
        state.board.canvas_rect = [0.0, 0.0, 800.0, 600.0];
        for (item_id, name, path) in [
            ("1", "Visible", vis_path.clone()),
            ("2", "Offscreen", off_path.clone()),
            ("3", "SelectedOff", sel_off_path.clone()),
        ] {
            state.board.item_meta_cache.insert(
                item_id.into(),
                ResolvedBoardItem {
                    local_id: None,
                    name: name.into(),
                    ext: "png".into(),
                    natural_w: 16,
                    natural_h: 16,
                    folders: Vec::new(),
                    media_path: Some(path),
                    swatch: None,
                },
            );
        }

        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (800.0, 600.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        assert!(rt.presented("board-item-bi-vis").is_some());
        assert!(
            rt.presented("board-item-bi-off").is_none(),
            "offscreen unselected card must be culled before building UI subtree"
        );
        assert!(
            rt.presented("board-item-bi-sel-off").is_some(),
            "selected card stays mounted even when panned offscreen"
        );
        // Visible card decoded; offscreen culled card was NEVER decoded or queued!
        assert!(assets::load_tile_cached(&vis_path).is_some());
        assert!(
            assets::load_tile_cached(&off_path).is_none()
                && !assets::has_pending_decode_for_path(&off_path),
            "culled offscreen card must never trigger tile decode"
        );
        // Panning to an empty region of a non-empty board must NOT show the empty-board hint.
        rt.state.active_board_mut().unwrap().viewport_x = -20_000.0;
        rt.state.board.clear_selection();
        rt.invalidate();
        rt.frame(0.0);
        assert!(rt.presented("board-empty-hint").is_none());
    }

    #[test]
    fn board_grayscale_tiles_convert_off_ui_thread_and_cache_rec709_pixels() {
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("colorful_board_card.png");
        // Distinct non-gray RGB so grayscale conversion is verifiable.
        image::RgbaImage::from_pixel(32, 24, image::Rgba([240, 40, 20, 200]))
            .save(&path)
            .unwrap();
        assets::invalidate_cached_path(&path);

        let (wake, frame) = mpsc::channel();
        let waker: rune::Waker = Arc::new(move || {
            let _ = wake.send(());
        });

        let edit = ItemEdit::default();
        // First call with an interactive waker MUST return None immediately (zero synchronous
        // pixel conversion on the UI thread) and schedule background decode + grayscale.
        assert!(
            assets::load_board_tile_async(&path, edit, true, Some(Arc::clone(&waker))).is_none(),
            "cache miss with waker must offload grayscale conversion off the UI thread"
        );

        // A busy decode queue also requests a new frame. Retry only on a real
        // wake, like the UI, and require the worker to populate the cache.
        let deadline = Instant::now() + Duration::from_secs(10);
        let gray = loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("tile timed out");
            frame
                .recv_timeout(remaining)
                .expect("no grayscale tile wake");
            if let Some(pixels) =
                assets::load_board_tile_async(&path, edit, true, Some(Arc::clone(&waker)))
            {
                break pixels;
            }
        };
        assert!(assets::load_grayscale_tile_cached(&path, edit).is_some());
        let expected_lum = ((240u32 * 54 + 40u32 * 183 + 20u32 * 19 + 128) >> 8) as u8;
        let checked = gray.with_rgba(|w, h, data| {
            assert_eq!((w, h), (32, 24));
            assert_eq!(
                &data[0..4],
                &[expected_lum, expected_lum, expected_lum, 200]
            );
            true
        });
        assert_eq!(checked, Some(true));
    }

    #[test]
    fn board_dialogs_preserve_edits_made_after_the_prompt_opens() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_owned());
        let id = state.create_board(Some("Spring".into()), &[]).unwrap();
        state.open_rename_board(&id);
        let mut remote = state.active_board().unwrap().clone();
        remote.items.push(item("new", 10.0, 20.0, 300.0, 120.0, 1));
        remote.background_hex = Some("#AABBCC".into());
        remote.viewport_x = 140.0;
        remote.updated_at_ms += 1;
        upsert_board(dir.path(), remote.clone()).unwrap();
        state.dialog_text = "Tokyo".into();
        assert!(state.dialog_confirm());
        let renamed = load_boards(dir.path()).unwrap().remove(0);
        assert_eq!(renamed.name, "Tokyo");
        assert_eq!(renamed.items, remote.items);
        assert_eq!(renamed.background_hex, remote.background_hex);
        assert_eq!(renamed.viewport_x, remote.viewport_x);
        assert_eq!(state.active_board(), Some(&renamed));

        state.open_delete_board(&id);
        let mut changed = renamed;
        // A client can save twice in the same millisecond. Compare the contents too.
        changed.items[0].note = Some("Keep this edit".into());
        upsert_board(dir.path(), changed.clone()).unwrap();
        assert!(!state.dialog_confirm());
        assert!(state.dialog.is_none());
        assert_eq!(state.active_board(), Some(&changed));
        assert_eq!(load_boards(dir.path()).unwrap(), [changed]);
        state.open_delete_board(&id);
        assert!(state.dialog_confirm());
        assert!(load_boards(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn board_rename_never_recreates_a_deleted_board_or_overwrites_a_new_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_owned());
        let id = state.create_board(Some("Spring".into()), &[]).unwrap();
        state.open_rename_board(&id);
        let mut remote = state.active_board().unwrap().clone();
        remote.name = "Already renamed".into();
        upsert_board(dir.path(), remote.clone()).unwrap();
        state.dialog_text = "Tokyo".into();
        assert!(!state.dialog_confirm());
        assert_eq!(load_boards(dir.path()).unwrap(), [remote]);
        assert!(state.dialog.is_none());
        state.open_rename_board(&id);
        phoenix_core::board::delete_board_by_id(dir.path(), &id).unwrap();
        state.dialog_text = "Do not recreate".into();
        assert!(!state.dialog_confirm());
        assert!(state.active_board().is_none());
        assert!(load_boards(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn desktop_board_rename_create_modal_and_delete_confirmation_gating() {
        use crate::dialogs::Dialog;

        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_path_buf());

        // 1. Creation modal opens prefilled with "Board 1" and creates with user-chosen name.
        state.open_create_board(vec![ItemId(1), ItemId(2)]);
        assert_eq!(state.dialog, Some(Dialog::CreateBoard));
        assert_eq!(state.dialog_text, "Board 1");
        state.dialog_text = "   ".to_string();
        assert!(
            !state.dialog_confirm(),
            "blank board name must keep create dialog open"
        );
        assert_eq!(state.dialog, Some(Dialog::CreateBoard));
        assert!(state.board.boards.is_empty());

        state.dialog_text = "Lighting Studies".to_string();
        assert!(state.dialog_confirm());
        assert_eq!(state.dialog, None);
        assert_eq!(state.board.boards.len(), 1);
        let board_id = state.board.boards[0].id.clone();
        assert_eq!(state.board.boards[0].name, "Lighting Studies");
        assert_eq!(state.board.boards[0].items.len(), 2);

        // 2. Rename dialog opens prefilled with current name, rejects blank, persists on confirm.
        state.open_rename_board(&board_id);
        assert_eq!(state.dialog, Some(Dialog::RenameBoard));
        assert_eq!(state.dialog_text, "Lighting Studies");
        assert_eq!(
            state.board.dialog_board_id.as_deref(),
            Some(board_id.as_str())
        );

        state.dialog_text = "   ".to_string();
        assert!(
            !state.dialog_confirm(),
            "blank rename must keep dialog open"
        );
        assert_eq!(state.dialog, Some(Dialog::RenameBoard));
        assert_eq!(state.board.boards[0].name, "Lighting Studies");

        state.dialog_text = "Character Turnarounds".to_string();
        assert!(state.dialog_confirm());
        assert_eq!(state.dialog, None);
        assert_eq!(state.board.dialog_board_id, None);
        assert_eq!(state.board.boards[0].name, "Character Turnarounds");

        let on_disk = load_boards(dir.path()).expect("load boards");
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].name, "Character Turnarounds");

        // 3. Delete confirmation gates deletion: opening does NOT delete; cancel keeps board;
        // confirm deletes board cleanly from memory and disk.
        state.open_delete_board(&board_id);
        assert_eq!(state.dialog, Some(Dialog::DeleteBoard));
        assert_eq!(
            state.board.dialog_board_id.as_deref(),
            Some(board_id.as_str())
        );
        assert_eq!(
            state.board.boards.len(),
            1,
            "opening delete confirmation must not delete immediately"
        );

        state.close_dialog();
        assert_eq!(state.dialog, None);
        assert_eq!(state.board.dialog_board_id, None);
        assert_eq!(state.board.boards.len(), 1, "cancelling keeps the board");

        // Read-only mode blocks rename and delete dialogs.
        state.prefs.read_only_mode = true;
        state.open_rename_board(&board_id);
        assert_eq!(state.dialog, None);
        state.open_delete_board(&board_id);
        assert_eq!(state.dialog, None);
        state.prefs.read_only_mode = false;

        // Confirming DeleteBoard actually deletes the board.
        state.open_delete_board(&board_id);
        assert_eq!(state.dialog, Some(Dialog::DeleteBoard));
        assert!(state.dialog_confirm());
        assert_eq!(state.dialog, None);
        assert!(state.board.boards.is_empty());
        assert!(load_boards(dir.path()).expect("load boards").is_empty());
    }

    #[test]
    fn marquee_selection_group_drag_escape_cancel_and_pan_preservation() {
        use phoenix_core::{ContentRating, Folder, MediaKind};
        use phoenix_protocol::ItemSummary;
        use rune::{Env, Runtime};

        let mut state = DesktopState {
            folders: vec![
                Folder {
                    id: FolderId(1),
                    eagle_id: None,
                    parent_id: None,
                    name: "Public".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 3,
                    eagle_extra_json: None,
                },
                Folder {
                    id: FolderId(2),
                    eagle_id: None,
                    parent_id: None,
                    name: "Vault".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 1,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 1,
                    eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
                },
            ],
            ..DesktopState::default()
        };
        let mk_summary = |id: u32, folder: FolderId| ItemSummary {
            id: ItemId(id),
            name: format!("item-{id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 100,
            height: 100,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: false,
            folders: vec![folder],
            thumbhash: None,
            palettes: Vec::new(),
        };
        state.set_window_items(vec![
            mk_summary(1, FolderId(1)),
            mk_summary(2, FolderId(1)),
            mk_summary(3, FolderId(1)),
            mk_summary(4, FolderId(2)),
        ]);

        let mut board = Moodboard::new("b-multi", "Multi Test", 1);
        board.viewport_x = 0.0;
        board.viewport_y = 0.0;
        board.viewport_zoom = 1.0;
        board.items = vec![
            BoardItem {
                id: "c1".into(),
                item_id: "1".into(),
                x: 100.0,
                y: 100.0,
                width: 100.0,
                height: 100.0,
                z_index: 1,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "c2".into(),
                item_id: "2".into(),
                x: 240.0,
                y: 120.0,
                width: 100.0,
                height: 100.0,
                z_index: 2,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "c3".into(),
                item_id: "3".into(),
                x: 700.0,
                y: 120.0,
                width: 100.0,
                height: 100.0,
                z_index: 3,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "c-locked".into(),
                item_id: "4".into(),
                x: 150.0,
                y: 110.0,
                width: 100.0,
                height: 100.0,
                z_index: 4,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
        ];
        state.board.boards = vec![board];
        state.open_board("b-multi");

        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1000.0, 700.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        // 1. Marquee drag on empty canvas draws visible marquee rectangle and selects intersecting
        // unlocked cards (`c1`, `c2`) while ignoring `c3` (outside) and `c-locked` (locked folder).
        rt.pointer_down(50.0, 50.0);
        rt.pointer_move(360.0, 260.0);
        rt.frame(0.1);
        assert!(
            rt.presented("board-marquee").is_some(),
            "active marquee drag must render visible marquee rectangle"
        );
        assert!(rt.state.board.is_selected("c1"));
        assert!(rt.state.board.is_selected("c2"));
        assert!(!rt.state.board.is_selected("c3"));
        assert!(
            !rt.state.board.is_selected("c-locked"),
            "marquee must never select cards in locked folders"
        );
        rt.pointer_up(360.0, 260.0);
        rt.frame(0.6);
        assert!(rt.state.board.drag.is_none());
        assert!(rt.find("board-marquee").is_none());
        assert!(rt.presented("board-marquee").is_none());
        assert_eq!(rt.state.board.selected_count(), 2);
        assert!(
            rt.presented("board-selection-badge").is_some(),
            "toolbar must show multi-selection badge"
        );

        // 2. Space+drag pans the canvas WITHOUT losing the active multi-selection.
        rt.state.board.space_panning = true;
        rt.pointer_down(450.0, 400.0);
        rt.pointer_move(500.0, 440.0);
        rt.frame(0.7);
        rt.pointer_up(500.0, 440.0);
        rt.frame(0.8);
        rt.state.board.space_panning = false;
        rt.frame(0.9);
        assert_eq!(rt.state.board.selected_count(), 2);
        assert!(rt.state.board.is_selected("c1") && rt.state.board.is_selected("c2"));
        assert!((rt.state.active_board().unwrap().viewport_x - (-50.0)).abs() < 1e-2);
        assert!((rt.state.active_board().unwrap().viewport_y - (-40.0)).abs() < 1e-2);

        // Reset viewport to (0, 0) for crisp coordinate assertions on group drag.
        {
            let b = rt.state.active_board_mut().unwrap();
            b.viewport_x = 0.0;
            b.viewport_y = 0.0;
        }
        rt.invalidate();
        rt.frame(1.0);
        rt.frame(1.1);

        // 3. Dragging any selected card moves the entire selected group together and records one
        // Undo step; unselected (`c3`) and locked (`c-locked`) cards stay put.
        let (c1_x, c1_y) = rt.find("board-item-c1").expect("c1 mounted");
        rt.pointer_down(c1_x, c1_y);
        rt.pointer_move(c1_x + 40.0, c1_y + 30.0);
        rt.frame(1.2);
        {
            let b = rt.state.active_board().unwrap();
            assert!((b.items[0].x - 140.0).abs() < 1e-2);
            assert!((b.items[0].y - 130.0).abs() < 1e-2);
            assert!((b.items[1].x - 280.0).abs() < 1e-2);
            assert!((b.items[1].y - 150.0).abs() < 1e-2);
            assert!((b.items[2].x - 700.0).abs() < 1e-2);
            assert!((b.items[3].x - 150.0).abs() < 1e-2);
        }
        rt.pointer_up(c1_x + 40.0, c1_y + 30.0);
        rt.frame(1.3);
        assert_eq!(rt.state.undo.undo_len(), 1);

        // Undo restores both moved cards in one step, Redo reapplies both.
        assert!(rt.state.undo_last_edit());
        {
            let b = rt.state.active_board().unwrap();
            assert!((b.items[0].x - 100.0).abs() < 1e-2);
            assert!((b.items[1].x - 240.0).abs() < 1e-2);
        }
        assert!(rt.state.redo_last_edit());
        {
            let b = rt.state.active_board().unwrap();
            assert!((b.items[0].x - 140.0).abs() < 1e-2);
            assert!((b.items[1].x - 280.0).abs() < 1e-2);
        }

        // 4. Pressing Escape during an active group drag restores all selected cards to start.
        rt.invalidate();
        rt.frame(1.4);
        let (c1_x2, c1_y2) = rt.find("board-item-c1").expect("c1 mounted");
        rt.pointer_down(c1_x2, c1_y2);
        rt.pointer_move(c1_x2 + 90.0, c1_y2 + 60.0);
        rt.frame(1.5);
        assert!((rt.state.active_board().unwrap().items[0].x - 230.0).abs() < 1e-2);
        assert!(rt.state.cancel_active_board_drag());
        {
            let b = rt.state.active_board().unwrap();
            assert!((b.items[0].x - 140.0).abs() < 1e-2);
            assert!((b.items[0].y - 130.0).abs() < 1e-2);
            assert!((b.items[1].x - 280.0).abs() < 1e-2);
            assert!((b.items[1].y - 150.0).abs() < 1e-2);
        }
        rt.pointer_up(c1_x2 + 90.0, c1_y2 + 60.0);
        rt.frame(1.6);
    }

    #[test]
    fn bulk_shortcuts_scoped_arrange_popover_and_undo_redo_respect_locks_and_read_only() {
        use phoenix_core::{ContentRating, Folder, MediaKind};
        use phoenix_protocol::ItemSummary;
        use rune::{Env, Mods, Runtime};

        let mut state = DesktopState {
            folders: vec![
                Folder {
                    id: FolderId(1),
                    eagle_id: None,
                    parent_id: None,
                    name: "Public".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 3,
                    eagle_extra_json: None,
                },
                Folder {
                    id: FolderId(2),
                    eagle_id: None,
                    parent_id: None,
                    name: "Vault".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 1,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 1,
                    eagle_extra_json: Some(r#"{"password":"vault"}"#.into()),
                },
            ],
            ..DesktopState::default()
        };
        let mk_summary = |id: u32, folder: FolderId| ItemSummary {
            id: ItemId(id),
            name: format!("item-{id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 200,
            height: 100,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: false,
            folders: vec![folder],
            thumbhash: None,
            palettes: Vec::new(),
        };
        state.set_window_items(vec![
            mk_summary(1, FolderId(1)),
            mk_summary(2, FolderId(1)),
            mk_summary(3, FolderId(1)),
            mk_summary(4, FolderId(2)),
        ]);

        let mut board = Moodboard::new("b-bulk", "Bulk Ops", 1);
        board.items = vec![
            BoardItem {
                id: "a".into(),
                item_id: "1".into(),
                x: 50.0,
                y: 120.0,
                width: 100.0,
                height: 100.0,
                z_index: 1,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "b".into(),
                item_id: "2".into(),
                x: 220.0,
                y: 40.0,
                width: 300.0,
                height: 150.0,
                z_index: 2,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "c".into(),
                item_id: "3".into(),
                x: 600.0,
                y: 350.0,
                width: 160.0,
                height: 120.0,
                z_index: 3,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "locked".into(),
                item_id: "4".into(),
                x: 900.0,
                y: 800.0,
                width: 180.0,
                height: 180.0,
                z_index: 4,
                flip_h: false,
                grayscale: false,
                rotation_deg: 15.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
        ];
        state.board.boards = vec![board];
        state.open_board("b-bulk");

        // Toggle selection via Shift-click helper: select `a` and `b`.
        state.board.select_single("a".into());
        state.board.toggle_selected("b".into());
        assert_eq!(state.board.selected_count(), 2);

        let key = |s: &str| KeyEvent {
            key: Key::Text(s.to_string()),
            mods: Mods::default(),
        };

        // Bulk H, G, r, ], [ apply to `a` and `b` only; `c` and `locked` stay unchanged.
        assert!(handle_board_key(&mut state, &key("h")));
        assert!(handle_board_key(&mut state, &key("g")));
        assert!(handle_board_key(&mut state, &key("r")));
        assert!(handle_board_key(&mut state, &key("]")));
        {
            let b = state.active_board().unwrap();
            assert!(b.items[0].flip_h && b.items[1].flip_h && !b.items[2].flip_h);
            assert!(b.items[0].grayscale && b.items[1].grayscale && !b.items[2].grayscale);
            assert!((b.items[0].rotation_deg - 90.0).abs() < 1e-3);
            assert!((b.items[1].rotation_deg - 90.0).abs() < 1e-3);
            assert!((b.items[2].rotation_deg - 0.0).abs() < 1e-3);
            assert!((b.items[3].rotation_deg - 15.0).abs() < 1e-3);
            assert!(b.items[0].z_index > b.items[2].z_index);
            assert!(b.items[1].z_index > b.items[2].z_index);
        }
        assert!(state.board.dirty_since_s.is_some());

        // Send selected (`a`, `b`) back below `c` and `locked`.
        assert!(handle_board_key(&mut state, &key("[")));
        {
            let b = state.active_board().unwrap();
            assert!(b.items[0].z_index < b.items[2].z_index);
            assert!(b.items[1].z_index < b.items[2].z_index);
        }

        // Undo reverses `[` in one step.
        assert!(state.undo_last_edit());
        {
            let b = state.active_board().unwrap();
            assert!(b.items[0].z_index > b.items[2].z_index);
            assert!(b.items[1].z_index > b.items[2].z_index);
        }

        // Scoped Align Top via Rune toolbar popover aligns `a` and `b`, leaves `c` & `locked` alone.
        // First reset rotation of `a` and `b` so top edges are exact `y`.
        assert!(handle_board_key(&mut state, &key("R")));
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let mut t = 0.1f64;
        let mut click = |rt: &mut Runtime<DesktopState>, k: &str| {
            let (x, y) = rt.find(k).unwrap_or_else(|| panic!("missing {k}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            t += 0.05;
            rt.frame(t);
            t += 0.5;
            rt.frame(t);
        };

        click(&mut rt, "board-tool-arrange-menu");
        assert!(rt.presented("board-arrange-popover").is_some());
        click(&mut rt, "board-align-top");
        assert!(!rt.state.board.arrange_menu_open);
        assert!(rt.find("board-arrange-popover").is_none());
        assert!(rt.presented("board-arrange-popover").is_none());
        {
            let b = rt.state.active_board().unwrap();
            assert!((b.items[0].y - 40.0).abs() < 1e-2);
            assert!((b.items[1].y - 40.0).abs() < 1e-2);
            assert!(
                (b.items[2].y - 350.0).abs() < 1e-2,
                "unselected card stays put"
            );
            assert!((b.items[3].y - 800.0).abs() < 1e-2, "locked card stays put");
        }

        // Scoped Match Width via popover normalizes widths of `a` and `b` to average (200.0).
        click(&mut rt, "board-tool-arrange-menu");
        click(&mut rt, "board-norm-width");
        {
            let b = rt.state.active_board().unwrap();
            assert!((b.items[0].width - 200.0).abs() < 1e-2);
            assert!((b.items[1].width - 200.0).abs() < 1e-2);
            assert!(
                (b.items[2].width - 160.0).abs() < 1e-2,
                "unselected card stays put"
            );
            assert!(
                (b.items[3].width - 180.0).abs() < 1e-2,
                "locked card stays put"
            );
        }

        // Scoped Pack Grid packs only `a` and `b` at their cluster origin, leaving `c` & `locked` alone.
        click(&mut rt, "board-tool-arrange-menu");
        click(&mut rt, "board-pack-grid");
        {
            let b = rt.state.active_board().unwrap();
            assert!((b.items[2].x - 600.0).abs() < 1e-2);
            assert!((b.items[2].y - 350.0).abs() < 1e-2);
            assert!((b.items[3].x - 900.0).abs() < 1e-2);
        }

        // Undo reverses scoped pack cleanly in one step.
        assert!(rt.state.undo_last_edit());
        assert!((rt.state.active_board().unwrap().items[0].width - 200.0).abs() < 1e-2);

        // Read-Only Mode blocks bulk actions, scoped arrange, and board Undo/Redo.
        rt.state.prefs.read_only_mode = true;
        assert!(!rt.state.align_active_board_items(BoardAlign::Left));
        assert!(
            !rt.state
                .normalize_active_board_items(BoardNormalize::MatchHeight)
        );
        assert!(!rt.state.auto_arrange_active_board());
        assert!(!rt.state.remove_selected_board_item());
        assert!(!rt.state.undo_last_edit());
        assert!(!rt.state.redo_last_edit());
        rt.state.prefs.read_only_mode = false;

        // Bulk Delete removes both selected cards in one step; Undo restores both!
        assert!(handle_board_key(
            &mut rt.state,
            &KeyEvent {
                key: Key::Delete,
                mods: Mods::default(),
            }
        ));
        assert_eq!(rt.state.active_board().unwrap().items.len(), 2);
        assert!(rt.state.undo_last_edit());
        assert_eq!(rt.state.active_board().unwrap().items.len(), 4);
        assert!(rt.state.redo_last_edit());
        assert_eq!(rt.state.active_board().unwrap().items.len(), 2);
    }

    fn wait_for_atomic_gt(counter: &std::sync::atomic::AtomicUsize, prev: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while counter.load(Ordering::SeqCst) <= prev && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            counter.load(Ordering::SeqCst) > prev,
            "timed out waiting for background worker wake"
        );
    }

    #[test]
    fn debounced_async_autosave_avoids_ui_rehydration_and_count_queries() {
        use std::sync::atomic::AtomicUsize;

        let (lib, dir) = crate::library::tests::seeded_library("moodboard-async-autosave");
        let lib = Arc::new(lib);
        let boot = lib.bootstrap().expect("bootstrap");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut state = DesktopState::from_library(Arc::clone(&lib), boot);
        state.waker = Some(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }));

        let data_dir = state.boards_data_dir().expect("data dir");
        let mut board = Moodboard::new("b-async", "Async Board", 10);
        board.items.push(BoardItem {
            id: "bi-1".into(),
            item_id: "1".into(),
            x: 10.0,
            y: 20.0,
            width: 200.0,
            height: 200.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        upsert_board(&data_dir, board).expect("seed board");
        state.load_boards_from_library();

        // Open board and let initial async hydration finish.
        let before_open = wakes.load(Ordering::SeqCst);
        state.open_board("b-async");
        wait_for_atomic_gt(&wakes, before_open);
        assert!(state.drain_aux());
        assert!(state.board.item_meta_cache.contains_key("1"));

        let meta_before = state.board.meta_query_count;
        let count_before = state.board.count_query_count;

        // Pan, zoom, and flip a card, then dispatch debounced autosave.
        state.zoom_active_board_by(1.5, Some((400.0, 300.0)));
        state.board.select_single("bi-1".into());
        assert!(state.toggle_selected_board_item_flip_h());
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - AUTOSAVE_DEBOUNCE_S - 0.1);

        let before_save = wakes.load(Ordering::SeqCst);
        assert!(state.poll_board_autosave());
        assert_eq!(state.board.autosave_dispatch_count, 1);
        assert!(state.board.autosave_job.is_some());

        wait_for_atomic_gt(&wakes, before_save);
        assert!(state.drain_board_autosave());
        assert!(state.board.autosave_job.is_none());
        assert!(state.board.dirty_board_ids.is_empty());

        // Zero rehydration or visible-count SQLite queries after geometry/viewport autosave.
        assert_eq!(state.board.meta_query_count, meta_before);
        assert_eq!(state.board.count_query_count, count_before);

        let on_disk = load_boards(&data_dir).expect("reload boards");
        assert_eq!(on_disk.len(), 1);
        assert!(on_disk[0].items[0].flip_h);
        assert!((on_disk[0].viewport_zoom - 1.5).abs() < 1e-3);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn in_flight_autosave_epoch_reconciliation_preserves_newer_edits_and_triggers_followup() {
        use phoenix_core::board::boards_lock_path;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut state = DesktopState {
            waker: Some(Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            })),
            ..DesktopState::default()
        };
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let id = state
            .create_board(Some("Epoch Board".into()), &[ItemId(1)])
            .expect("create");
        let item_id = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(item_id);

        // Hold the cross-process lock file so job 1 pauses deterministically in flight.
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(boards_lock_path(dir.path()))
            .expect("open lock");
        lock_file.lock().expect("lock boards");

        // Edit 1: flip_h + viewport_x = 100.
        assert!(state.toggle_selected_board_item_flip_h());
        state.active_board_mut().unwrap().viewport_x = 100.0;
        state.mark_boards_dirty();
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - AUTOSAVE_DEBOUNCE_S - 0.1);

        let before_job1 = wakes.load(Ordering::SeqCst);
        assert!(state.poll_board_autosave());
        assert!(state.board.autosave_job.is_some());

        // Edit 2 arrives WHILE job 1 is blocked on `.boards.json.lock`.
        assert!(state.toggle_selected_board_item_grayscale());
        state.active_board_mut().unwrap().viewport_x = 250.0;
        state.mark_boards_dirty();
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - AUTOSAVE_DEBOUNCE_S - 0.1);
        // At most one serialized autosave job runs at a time.
        assert!(!state.poll_board_autosave());

        // Release the lock so job 1 completes writing Edit 1 to disk.
        drop(lock_file);
        wait_for_atomic_gt(&wakes, before_job1);
        assert!(state.drain_board_autosave());

        // Edit 2 must NOT be overwritten, and a follow-up save must remain scheduled.
        let board = state.active_board().unwrap();
        assert!(board.items[0].flip_h);
        assert!(board.items[0].grayscale);
        assert!((board.viewport_x - 250.0).abs() < 1e-3);
        assert!(state.board.dirty_board_ids.contains(&id));
        assert!(state.board.dirty_since_s.is_some());

        // Follow-up job 2 saves Edit 2 cleanly without a false optimistic-concurrency error.
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - AUTOSAVE_DEBOUNCE_S - 0.1);
        let before_job2 = wakes.load(Ordering::SeqCst);
        assert!(state.poll_board_autosave());
        wait_for_atomic_gt(&wakes, before_job2);
        assert!(state.drain_board_autosave());
        assert!(
            state.status_toast.is_none()
                || !state
                    .status_toast
                    .as_ref()
                    .unwrap()
                    .contains("Could not save")
        );
        assert!(state.board.dirty_board_ids.is_empty());

        let on_disk = load_boards(dir.path()).expect("reload");
        assert!(on_disk[0].items[0].flip_h);
        assert!(on_disk[0].items[0].grayscale);
        assert!((on_disk[0].viewport_x - 250.0).abs() < 1e-3);
    }

    #[test]
    fn flush_dirty_boards_save_waits_for_in_flight_autosave_and_persists_latest_state() {
        use phoenix_core::board::boards_lock_path;

        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let _id = state
            .create_board(Some("Barrier Board".into()), &[ItemId(1)])
            .expect("create");
        let item_id = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(item_id);

        // Hold `.boards.json.lock` briefly on a helper thread so job 1 is guaranteed in flight
        // when `flush_dirty_boards_save` runs.
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(boards_lock_path(dir.path()))
            .expect("open lock");
        lock_file.lock().expect("lock boards");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            drop(lock_file);
        });

        // Edit 1 dispatched to background worker.
        state.active_board_mut().unwrap().viewport_x = 120.0;
        state.mark_boards_dirty();
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - AUTOSAVE_DEBOUNCE_S - 0.1);
        assert!(state.poll_board_autosave());
        assert!(state.board.autosave_job.is_some());

        // Edit 2 made immediately before lifecycle barrier flush.
        assert!(state.toggle_selected_board_item_flip_h());
        state.active_board_mut().unwrap().viewport_x = 420.0;
        state.mark_boards_dirty();

        assert!(state.flush_dirty_boards_save());
        releaser.join().expect("join releaser");
        assert!(state.board.autosave_job.is_none());
        assert!(state.board.dirty_board_ids.is_empty());

        let on_disk = load_boards(dir.path()).expect("reload");
        assert!(on_disk[0].items[0].flip_h);
        assert!((on_disk[0].viewport_x - 420.0).abs() < 1e-3);
    }

    #[test]
    fn autosave_remote_merge_hydrates_only_missing_active_items_and_preserves_conflicts() {
        use std::sync::atomic::AtomicUsize;

        let (lib, dir) = crate::library::tests::seeded_library("moodboard-remote-merge");
        let lib = Arc::new(lib);
        let boot = lib.bootstrap().expect("bootstrap");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut state = DesktopState::from_library(Arc::clone(&lib), boot);
        state.waker = Some(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }));

        let data_dir = state.boards_data_dir().expect("data dir");
        let mut board = Moodboard::new("b-merge", "Original Name", 10);
        board.items.push(BoardItem {
            id: "bi-1".into(),
            item_id: "1".into(),
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        upsert_board(&data_dir, board.clone()).expect("seed");
        state.load_boards_from_library();

        let before_open = wakes.load(Ordering::SeqCst);
        state.open_board("b-merge");
        wait_for_atomic_gt(&wakes, before_open);
        assert!(state.drain_aux());
        assert!(state.board.item_meta_cache.contains_key("1"));
        assert!(!state.board.item_meta_cache.contains_key("2"));

        // External `phoenixd` adds item 2 and renames the active board on disk.
        let mut remote = board;
        remote.name = "Renamed By Daemon".into();
        remote.items.push(BoardItem {
            id: "bi-2".into(),
            item_id: "2".into(),
            x: 240.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            z_index: 2,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        upsert_board(&data_dir, remote.clone()).expect("daemon write");

        // Desktop pans viewport only -> merges cleanly and delta-hydrates item 2 off-thread.
        state.zoom_active_board_by(1.25, Some((300.0, 200.0)));
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - AUTOSAVE_DEBOUNCE_S - 0.1);
        let before_save = wakes.load(Ordering::SeqCst);
        assert!(state.poll_board_autosave());
        wait_for_atomic_gt(&wakes, before_save);
        assert!(state.drain_board_autosave());
        assert_eq!(state.active_board().unwrap().name, "Renamed By Daemon");
        assert_eq!(state.active_board().unwrap().items.len(), 2);
        assert!(state.board.item_meta_cache.contains_key("1"));
        assert!(state.board.item_meta_cache.contains_key("2"));

        // Conflicting concurrent card edit from `phoenixd` surfaces error toast and keeps dirty state.
        let mut conflict = state.active_board().unwrap().clone();
        conflict.items[0].note = Some("remote note".into());
        upsert_board(&data_dir, conflict).expect("daemon conflict write");

        state.board.select_single("bi-1".into());
        assert!(state.toggle_selected_board_item_flip_h());
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - AUTOSAVE_DEBOUNCE_S - 0.1);
        let before_conflict = wakes.load(Ordering::SeqCst);
        assert!(state.poll_board_autosave());
        wait_for_atomic_gt(&wakes, before_conflict);
        assert!(state.drain_board_autosave());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("moodboard changed elsewhere")),
            "expected conflict toast, got {:?}",
            state.status_toast
        );
        assert!(state.board.dirty_board_ids.contains("b-merge"));
        assert!(state.board.pending_item_bases.contains_key("b-merge"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn async_board_hydration_ignores_aux_contention_and_drops_stale_generations() {
        use std::sync::atomic::AtomicUsize;

        let (lib, dir) = crate::library::tests::seeded_library("moodboard-async-hydrate");
        let lib = Arc::new(lib);
        let boot = lib.bootstrap().expect("bootstrap");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut state = DesktopState::from_library(Arc::clone(&lib), boot);
        state.waker = Some(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }));

        let data_dir = state.boards_data_dir().expect("data dir");
        let mut board_a = Moodboard::new("b-a", "Board A", 1);
        board_a.items.push(BoardItem {
            id: "bi-a".into(),
            item_id: "1".into(),
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        let mut board_b = Moodboard::new("b-b", "Board B", 2);
        board_b.items.push(BoardItem {
            id: "bi-b".into(),
            item_id: "2".into(),
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        upsert_board(&data_dir, board_a).expect("save A");
        upsert_board(&data_dir, board_b).expect("save B");
        state.load_boards_from_library();

        // Hold `aux_conn` on this thread while `board_worker` hydrates Board A: must complete
        // promptly on its own dedicated read-only WAL connection without blocking or deadlocking.
        let aux_guard = lib.lock_aux_for_test();
        let before_a = wakes.load(Ordering::SeqCst);
        state.open_board("b-a");
        // Must return immediately without synchronous UI-thread population.
        assert!(state.board.item_meta_cache.is_empty());
        assert!(state.board.pending_hydration.is_some());
        wait_for_atomic_gt(&wakes, before_a);
        drop(aux_guard);
        assert!(state.drain_aux());
        assert!(state.board.item_meta_cache.contains_key("1"));
        assert_eq!(state.board.hydrated_board_id.as_deref(), Some("b-a"));

        // Stale delivery after rapid switch back to warm Board A must be dropped.
        let before_b = wakes.load(Ordering::SeqCst);
        state.open_board("b-b");
        wait_for_atomic_gt(&wakes, before_b);
        // Before draining Board B's queued delivery, switch back to already-warm Board A.
        state.open_board("b-a");
        assert!(
            !state.drain_aux(),
            "stale Board B hydration must be dropped"
        );
        assert_eq!(state.board.hydrated_board_id.as_deref(), Some("b-a"));
        assert!(!state.board.item_meta_cache.contains_key("2"));

        // Stale delivery after app lock must be dropped and never leak metadata.
        let before_b2 = wakes.load(Ordering::SeqCst);
        state.open_board("b-b");
        wait_for_atomic_gt(&wakes, before_b2);
        state.engage_lock_for_tests();
        assert!(
            !state.drain_aux(),
            "hydration after app lock must be dropped"
        );
        assert!(state.board.item_meta_cache.is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bounded_cross_board_cache_reuses_recent_boards_evicts_lru_and_skips_disk_probes() {
        let (lib, dir) = crate::library::tests::seeded_library("moodboard-lru-cache");
        // Insert extra items 3..=5 so we can open 5 distinct boards (> MAX_CACHED_BOARDS = 4).
        {
            use phoenix_db::items::ItemRepository as _;
            let mut db = phoenix_db::PhoenixDb::open(dir.join("phoenix.db")).expect("open db");
            let extra: Vec<phoenix_core::Item> = (3..=5u32)
                .map(|id| phoenix_core::Item {
                    id: ItemId(id),
                    eagle_id: phoenix_core::EagleId(format!("EAGLE0000000{id}")),
                    name: format!("item{id}"),
                    ext: "png".into(),
                    kind: phoenix_core::MediaKind::Image,
                    size_bytes: 100,
                    width: 100,
                    height: 100,
                    duration_ms: None,
                    created_at_ms: 1,
                    modified_at_ms: 1,
                    rating: 0,
                    content_rating: phoenix_core::ContentRating::Unrated,
                    favourite: false,
                    seen: false,
                    trashed_at_ms: None,
                    url: None,
                    annotation: None,
                    blake3_hash: None,
                    phash: None,
                    thumbhash: None,
                    folders: Vec::new(),
                    tags: Vec::new(),
                    palettes: Vec::new(),
                    eagle_extra_json: None,
                })
                .collect();
            db.upsert_items_batch(&extra).expect("insert extra items");
        }
        let lib = Arc::new(lib);
        // Seed `resolved_thumbs` for item 1 and `item_media_paths` for item 2 to verify 0 disk probes.
        let thumb1 = PathBuf::from("/cached/resolved_thumb_1.png");
        let media2 = PathBuf::from("/cached/item_media_2.png");
        lib.insert_resolved_thumb_for_test(ItemId(1), thumb1.clone());

        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState::from_library(Arc::clone(&lib), boot);
        state
            .item_media_paths
            .insert(ItemId(2), (media2.clone(), 0));

        let data_dir = state.boards_data_dir().expect("data dir");
        for i in 1..=5u32 {
            let mut b = Moodboard::new(format!("b-{i}"), format!("Board {i}"), i64::from(i));
            b.items.push(BoardItem {
                id: format!("bi-{i}"),
                item_id: i.to_string(),
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 200.0,
                z_index: 1,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            });
            upsert_board(&data_dir, b).expect("save board");
        }
        state.load_boards_from_library();

        // Switch between Board 1 and Board 2 five times: hydrate only once per board, 0 disk probes!
        for _ in 0..5 {
            state.open_board("b-1");
            state.open_board("b-2");
        }
        assert_eq!(state.board.meta_query_count, 2);
        assert_eq!(lib.board_disk_probe_count_for_test(), 0);
        assert_eq!(
            state
                .board
                .item_meta_cache
                .get("1")
                .and_then(|m| m.media_path.as_ref()),
            Some(&thumb1)
        );
        assert_eq!(
            state
                .board
                .item_meta_cache
                .get("2")
                .and_then(|m| m.media_path.as_ref()),
            Some(&media2)
        );

        // Opening Boards 3, 4, 5 exceeds MAX_CACHED_BOARDS (4) and evicts the LRU board (`b-1`).
        state.open_board("b-3");
        state.open_board("b-4");
        state.open_board("b-5");
        assert_eq!(state.board.cached_boards_lru.len(), MAX_CACHED_BOARDS);
        assert!(
            !state.board.item_meta_cache.contains_key("1"),
            "LRU board b-1's exclusive item must be evicted once cache exceeds MAX_CACHED_BOARDS"
        );
        assert!(state.board.item_meta_cache.contains_key("2"));
        assert!(state.board.item_meta_cache.contains_key("5"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bootstrap_parses_boards_json_off_thread_and_install_library_uses_preparsed_boards() {
        use phoenix_core::board::boards_file_path;

        let (lib, dir) = crate::library::tests::seeded_library("moodboard-bootstrap-parse");
        let data_dir = lib.data_dir().to_path_buf();
        upsert_board(&data_dir, Moodboard::new("boot-1", "Boot One", 1)).expect("seed 1");
        upsert_board(&data_dir, Moodboard::new("boot-2", "Boot Two", 2)).expect("seed 2");

        // `bootstrap()` parses `boards.json` off the UI thread.
        let boot = lib.bootstrap().expect("bootstrap");
        assert_eq!(boot.boards.as_ref().expect("parsed boards").len(), 2);

        // Delete `boards.json` before `install_library`: proves UI thread never re-reads disk.
        std::fs::remove_file(boards_file_path(&data_dir)).expect("remove boards.json");
        let mut state = DesktopState::default();
        state.install_library(Arc::new(lib), boot);
        assert_eq!(state.board.boards.len(), 2);
        assert!(!state.board.load_failed);

        // Corrupt `boards.json` sets `load_failed = true` via bootstrap and blocks overwriting.
        let (lib2, dir2) = crate::library::tests::seeded_library("moodboard-bootstrap-corrupt");
        let corrupt_path = boards_file_path(lib2.data_dir());
        std::fs::write(&corrupt_path, b"{not-valid-json").expect("write corrupt");
        let boot2 = lib2
            .bootstrap()
            .expect("bootstrap with corrupt boards.json");
        assert!(boot2.boards.is_err());
        let mut state2 = DesktopState::from_library(Arc::new(lib2), boot2);
        assert!(state2.board.load_failed);
        assert!(
            state2
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Could not load moodboards"))
        );
        state2.board.dirty_board_ids.insert("ghost".into());
        assert!(!state2.flush_dirty_boards_save());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), b"{not-valid-json");

        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    fn probe_item(id: &str, item_id: &str) -> BoardItem {
        let mut it = item(id, 0.0, 0.0, 200.0, 200.0, 1);
        it.item_id = item_id.into();
        it
    }

    fn probe_state(tag: &str) -> (DesktopState, Arc<std::sync::atomic::AtomicUsize>, PathBuf) {
        let (lib, dir) = crate::library::tests::seeded_library(tag);
        let lib = Arc::new(lib);
        let boot = lib.bootstrap().unwrap();
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cb = Arc::clone(&wakes);
        let mut state = DesktopState::from_library(lib, boot);
        state.waker = Some(Arc::new(move || {
            cb.fetch_add(1, Ordering::SeqCst);
        }));
        let data_dir = state.boards_data_dir().unwrap();
        let mut a = Moodboard::new("b-a", "A", 1);
        a.items.push(probe_item("bi-a", "1"));
        upsert_board(&data_dir, a).unwrap();
        state.load_boards_from_library();
        (state, wakes, dir)
    }

    fn probe_settle(state: &mut DesktopState) {
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            state.drain_aux();
        }
    }

    #[test]
    fn nav_away_then_back_and_unlock_after_tree_change_rehydrate() {
        // Navigating away before hydration finishes must clear pending_hydration so returning hydrates.
        let (mut state, wakes, dir) = probe_state("probe-nav");
        let before = wakes.load(Ordering::SeqCst);
        state.open_board("b-a");
        state.active_view = ActiveView::AllItems;
        wait_for_atomic_gt(&wakes, before);
        probe_settle(&mut state);
        state.open_board("b-a");
        probe_settle(&mut state);
        assert!(
            state.board.item_meta_cache.contains_key("1"),
            "stuck on placeholders: pending={:?}",
            state.board.pending_hydration
        );
        let _ = std::fs::remove_dir_all(dir);

        // Folder tree change while locked must not strand pending_hydration after unlock.
        let (mut state, _w, dir2) = probe_state("probe-lock");
        state.open_board("b-a");
        probe_settle(&mut state);
        assert!(state.board.item_meta_cache.contains_key("1"));
        state.engage_lock_for_tests();
        state.touch_folder_tree();
        probe_settle(&mut state);
        state.lock.locked = false;
        state.refresh_board_visible_counts();
        state.ensure_active_board_cache();
        probe_settle(&mut state);
        assert!(
            state.board.item_meta_cache.contains_key("1"),
            "stuck after unlock: pending={:?}",
            state.board.pending_hydration
        );
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn autosave_drain_defers_during_drag_and_delete_targets_correct_board_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        state.create_board(None, &[ItemId(1)]).unwrap();
        let id = state.active_board().unwrap().items[0].id.clone();
        state.mark_boards_dirty();
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - 1.0);
        assert!(state.poll_board_autosave());
        let before_snapshot = state.active_board().unwrap().items.clone();
        let active_id = state.active_board().unwrap().id.clone();
        state.board.drag = Some(BoardDrag::MoveItems {
            items: HashMap::from([(id, (before_snapshot[0].x, before_snapshot[0].y))]),
            before_snapshot: before_snapshot.clone(),
        });
        state.active_board_mut().unwrap().items[0].x = 777.0;
        // Wait for worker to finish while drag is active; drain must defer without snapping card back.
        for _ in 0..50 {
            assert!(!state.drain_board_autosave());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(state.active_board().unwrap().items[0].x, 777.0);
        // Once drag ends and records the move undo/dirty state, drain reconciles cleanly without losing 777.0.
        state.board.drag = None;
        let after_snapshot = state.active_board().unwrap().items.clone();
        state.record_board_items_undo("Move", active_id, before_snapshot, after_snapshot);
        state.mark_boards_dirty();
        for _ in 0..200 {
            if state.drain_board_autosave() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(state.board.autosave_job.is_none());
        assert_eq!(state.active_board().unwrap().items[0].x, 777.0);

        // Delete resolves board index by ID AFTER waiting for in-flight autosave.
        let dir2 = tempfile::tempdir().unwrap();
        for bid in ["x", "y", "z"] {
            upsert_board(dir2.path(), Moodboard::new(bid, bid, 1)).unwrap();
        }
        let mut state2 = DesktopState::default();
        state2.board.data_dir_override = Some(dir2.path().to_path_buf());
        state2.load_boards_from_library();
        state2.open_board("z");
        phoenix_core::board::delete_board_by_id(dir2.path(), "x").unwrap();
        state2.mark_boards_dirty();
        state2.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - 1.0);
        assert!(state2.poll_board_autosave());
        let _ = state2.delete_board("y");
        let left: Vec<String> = load_boards(dir2.path())
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(left, vec!["z".to_string()]);
    }

    #[test]
    fn viewport_autosave_does_not_requery_known_missing_items() {
        let (mut state, _w, dir) = probe_state("probe-missing");
        let data_dir = state.boards_data_dir().unwrap();
        let mut a = load_boards(&data_dir).unwrap().remove(0);
        a.items.push(probe_item("bi-gone", "99999"));
        upsert_board(&data_dir, a).unwrap();
        state.load_boards_from_library();
        state.open_board("b-a");
        probe_settle(&mut state);
        let q = state.board.meta_query_count;
        state.zoom_active_board_by(1.5, None);
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - 1.0);
        assert!(state.poll_board_autosave());
        for _ in 0..200 {
            if state.drain_board_autosave() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            state.board.meta_query_count, q,
            "viewport-only autosave re-queried already-checked missing item"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sticky_note_creation_rendering_editing_clearing_and_v1_mobile_roundtrip() {
        use crate::dialogs::Dialog;
        use phoenix_core::board::{
            BOARD_NOTE_ITEM_ID, BOARDS_SCHEMA_VERSION, MAX_BOARD_NOTE_CHARS, boards_file_path,
        };
        use rune::{Env, Key, KeyEvent, Mods, Runtime};
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
        let wakes = Arc::new(AtomicUsize::new(0));
        let waker_counter = Arc::clone(&wakes);
        let mut state = DesktopState {
            waker: Some(Arc::new(move || {
                waker_counter.fetch_add(1, Ordering::SeqCst);
            })),
            ..DesktopState::default()
        };
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let board_id = state
            .create_board(Some("Story Notes".into()), &[ItemId(1)])
            .expect("board");
        let image_placement_id = state.active_board().unwrap().items[0].id.clone();

        // 1. Pressing `N` shortcut opens Dialog::EditBoardNote for a new sticky note.
        let n_key = KeyEvent {
            key: Key::Text("n".into()),
            mods: Mods::default(),
        };
        assert!(handle_board_key(&mut state, &n_key));
        assert_eq!(state.dialog, Some(Dialog::EditBoardNote));

        // Confirming with blank text does NOT add an empty sticky note.
        state.dialog_text = "   \n\t  ".to_string();
        assert!(!state.dialog_confirm());
        assert_eq!(state.active_board().unwrap().items.len(), 1);

        // Confirming with overlong text truncates cleanly at MAX_BOARD_NOTE_CHARS.
        let overlong = format!("Warm key light\n{}", "a".repeat(MAX_BOARD_NOTE_CHARS + 50));
        state.dialog_text = overlong;
        assert!(state.dialog_confirm());
        assert_eq!(state.dialog, None);
        assert_eq!(state.active_board().unwrap().items.len(), 2);

        let sticky = state
            .active_board()
            .unwrap()
            .items
            .iter()
            .find(|it| it.is_sticky_note())
            .expect("sticky note created")
            .clone();
        assert_eq!(sticky.item_id, BOARD_NOTE_ITEM_ID);
        assert_eq!(
            sticky.note.as_deref().unwrap().chars().count(),
            MAX_BOARD_NOTE_CHARS
        );

        // 2. Edit the sticky note to concise multiline text and persist via Batch D async autosave.
        assert!(state.open_edit_board_note(&sticky.id));
        assert_eq!(state.dialog, Some(Dialog::EditBoardNote));
        state.dialog_text = "Key light from upper left\nKeep shadows cool".to_string();
        assert!(state.dialog_confirm());
        let sticky_after_edit = state
            .active_board()
            .unwrap()
            .items
            .iter()
            .find(|it| it.id == sticky.id)
            .unwrap()
            .clone();
        assert_eq!(
            sticky_after_edit.note.as_deref(),
            Some("Key light from upper left\nKeep shadows cool")
        );

        // Add and then clear a caption on the image card: card MUST remain, caption removed.
        assert!(state.open_edit_board_note(&image_placement_id));
        state.dialog_text = "Reference pose".to_string();
        assert!(state.dialog_confirm());
        assert_eq!(
            state
                .active_board()
                .unwrap()
                .items
                .iter()
                .find(|it| it.id == image_placement_id)
                .and_then(|it| it.note.as_deref()),
            Some("Reference pose")
        );
        assert!(state.open_edit_board_note(&image_placement_id));
        state.dialog_text = "   ".to_string();
        assert!(state.dialog_confirm());
        assert!(
            state
                .active_board()
                .unwrap()
                .items
                .iter()
                .any(|it| it.id == image_placement_id && it.note.is_none()),
            "clearing image caption must keep the image card and remove only its note"
        );

        // 3. Batch D async autosave writes v1 boards.json compatible with Suzaku Mobile.
        let prev_wakes = wakes.load(Ordering::SeqCst);
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - 1.0);
        assert!(state.poll_board_autosave());
        wait_for_atomic_gt(&wakes, prev_wakes);
        assert!(state.drain_board_autosave());

        let raw_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(boards_file_path(dir.path())).expect("read boards.json"),
        )
        .expect("parse json");
        assert_eq!(raw_json["version"], BOARDS_SCHEMA_VERSION);
        let disk_boards = load_boards(dir.path()).expect("load boards");
        assert_eq!(disk_boards.len(), 1);
        assert!(disk_boards[0].items.iter().any(|it| it.is_sticky_note()));

        // 4. Render in headless Rune runtime: sticky note renders dedicated note card (not
        // missing-image placeholder), and clicking toolbar `+ Note` opens the note dialog.
        state.fit_active_board();
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.presented(&format!("board-note-card-{}", sticky.id))
                .is_some(),
            "sticky note must render dedicated styled note card"
        );
        assert!(
            rt.presented(&format!("board-note-text-{}", sticky.id))
                .is_some(),
            "sticky note must render wrapped note text element"
        );

        let (nx, ny) = rt
            .find("board-tool-add-note")
            .expect("toolbar add-note button");
        rt.pointer_down(nx, ny);
        rt.pointer_up(nx, ny);
        rt.frame(0.0);
        assert_eq!(rt.state.dialog, Some(Dialog::EditBoardNote));
        rt.state.close_dialog();

        // 5. Clearing text on a sticky note removes the sticky note, and Undo restores it.
        assert!(rt.state.set_board_item_note(&board_id, &sticky.id, "  "));
        assert!(
            !rt.state
                .active_board()
                .unwrap()
                .items
                .iter()
                .any(|it| it.id == sticky.id),
            "clearing sticky note text must remove the sticky note"
        );
        assert!(rt.state.undo_last_edit());
        assert!(
            rt.state
                .active_board()
                .unwrap()
                .items
                .iter()
                .any(|it| it.id == sticky.id
                    && it.note.as_deref() == Some("Key light from upper left\nKeep shadows cool")),
            "undo must restore removed sticky note"
        );
        assert!(rt.state.redo_last_edit());
        assert!(
            !rt.state
                .active_board()
                .unwrap()
                .items
                .iter()
                .any(|it| it.id == sticky.id)
        );
    }

    #[test]
    fn card_opacity_toolbar_popover_presets_clamp_multiselect_and_undo() {
        use phoenix_core::board::MIN_UI_OPACITY;
        use rune::{Env, Runtime};

        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let board_id = state
            .create_board(Some("Layering".into()), &[ItemId(1), ItemId(2)])
            .expect("board");
        let id_a = state.active_board().unwrap().items[0].id.clone();
        let id_b = state.active_board().unwrap().items[1].id.clone();
        state.board.select_single(id_a.clone());

        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let click = |rt: &mut Runtime<DesktopState>, key: &str| {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.0);
            rt.frame(1.0 / 60.0);
        };

        // Open opacity popover and pick 50% preset.
        click(&mut rt, "board-tool-opacity");
        assert!(rt.state.board.opacity_menu_open);
        assert!(rt.presented("board-opacity-popover").is_some());
        click(&mut rt, "board-opacity-50");
        assert!((rt.state.active_board().unwrap().items[0].opacity - 0.50).abs() < 1e-3);
        assert!((rt.state.active_board().unwrap().items[1].opacity - 1.0).abs() < 1e-3);

        // Step down and clamp at visible minimum (0.10).
        click(&mut rt, "board-opacity-10");
        assert!((rt.state.active_board().unwrap().items[0].opacity - MIN_UI_OPACITY).abs() < 1e-3);
        assert!(!rt.state.set_selected_board_items_opacity(0.0));
        assert!((rt.state.active_board().unwrap().items[0].opacity - MIN_UI_OPACITY).abs() < 1e-3);
        assert!(rt.state.step_selected_board_items_opacity(0.15));
        assert!((rt.state.active_board().unwrap().items[0].opacity - 0.25).abs() < 1e-3);

        // Multi-select both cards and set 75% in one atomic undoable step.
        rt.state.board.toggle_selected(id_b.clone());
        assert_eq!(rt.state.board.selected_count(), 2);
        assert!(rt.state.set_selected_board_items_opacity(0.75));
        assert!((rt.state.active_board().unwrap().items[0].opacity - 0.75).abs() < 1e-3);
        assert!((rt.state.active_board().unwrap().items[1].opacity - 0.75).abs() < 1e-3);

        // Undo restores distinct prior opacities (0.25 and 1.0); Redo reapplies 0.75.
        assert!(rt.state.undo_last_edit());
        assert!((rt.state.active_board().unwrap().items[0].opacity - 0.25).abs() < 1e-3);
        assert!((rt.state.active_board().unwrap().items[1].opacity - 1.0).abs() < 1e-3);
        assert!(rt.state.redo_last_edit());
        assert!((rt.state.active_board().unwrap().items[0].opacity - 0.75).abs() < 1e-3);
        assert!((rt.state.active_board().unwrap().items[1].opacity - 0.75).abs() < 1e-3);

        // Persist cleanly to boards.json v1.
        assert!(rt.state.flush_dirty_boards_save());
        let saved = load_boards(dir.path()).expect("load boards");
        let board = saved.iter().find(|b| b.id == board_id).unwrap();
        assert!((board.items[0].opacity - 0.75).abs() < 1e-3);
        assert!((board.items[1].opacity - 0.75).abs() < 1e-3);
    }

    #[test]
    fn read_only_and_locked_folder_guards_for_notes_opacity_and_export() {
        use phoenix_core::{ContentRating, Folder, MediaKind};
        use phoenix_protocol::ItemSummary;

        let out_dir = tempfile::tempdir().expect("out dir");
        let mut state = DesktopState {
            folders: vec![
                Folder {
                    id: FolderId(1),
                    eagle_id: None,
                    parent_id: None,
                    name: "Public".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 0,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 1,
                    eagle_extra_json: None,
                },
                Folder {
                    id: FolderId(2),
                    eagle_id: None,
                    parent_id: None,
                    name: "Vault".into(),
                    description: None,
                    tags: Vec::new(),
                    modified_at_ms: 0,
                    sort_order: 1,
                    cover_item_id: None,
                    pinned: false,
                    unseen_count: 0,
                    item_count: 1,
                    eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
                },
            ],
            ..DesktopState::default()
        };
        let mk_summary = |id: u32, folder: FolderId, rgb: (u8, u8, u8)| ItemSummary {
            id: ItemId(id),
            name: format!("card-{id}"),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 200,
            height: 200,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: ContentRating::Safe,
            favourite: false,
            seen: false,
            folders: vec![folder],
            thumbhash: None,
            palettes: vec![phoenix_core::ColorSwatch {
                r: rgb.0,
                g: rgb.1,
                b: rgb.2,
                ratio: 1.0,
                oklab_bin: 0,
            }],
        };
        // Public card is bright blue; locked vault card is bright red.
        state.set_window_items(vec![
            mk_summary(1, FolderId(1), (20, 90, 220)),
            mk_summary(2, FolderId(2), (240, 10, 10)),
        ]);

        let mut board = Moodboard::new("b-guard", "Guard Board", 0);
        board.background_hex = Some("#101014".into());
        board.items = vec![
            BoardItem {
                id: "bi-pub".into(),
                item_id: "1".into(),
                x: 0.0,
                y: 0.0,
                width: 120.0,
                height: 120.0,
                z_index: 1,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: None,
                crop: None,
            },
            BoardItem {
                id: "bi-locked".into(),
                item_id: "2".into(),
                x: 200.0,
                y: 0.0,
                width: 120.0,
                height: 120.0,
                z_index: 2,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: Some("SECRET".into()),
                crop: None,
            },
            BoardItem {
                id: "bi-sticky".into(),
                item_id: BOARD_NOTE_ITEM_ID.into(),
                x: 0.0,
                y: 150.0,
                width: 180.0,
                height: 100.0,
                z_index: 3,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: Some("Public note".into()),
                crop: None,
            },
        ];
        state.board.boards = vec![board];
        state.open_board("b-guard");

        // Sticky note stays visible alongside public card even when a locked folder exists.
        assert_eq!(state.visible_board_item_count(), 2);

        // Locked item rejects note edits and opacity edits.
        assert!(!state.open_edit_board_note("bi-locked"));
        assert!(!state.set_board_item_note("b-guard", "bi-locked", "Tampered"));
        state.board.select_single("bi-locked".into());
        assert!(!state.set_selected_board_items_opacity(0.4));
        assert_eq!(
            state.active_board().unwrap().items[1].note.as_deref(),
            Some("SECRET")
        );
        assert!((state.active_board().unwrap().items[1].opacity - 1.0).abs() < 1e-4);

        // Read-only mode blocks all mutations, yet ALLOWS PNG and PDF export.
        state.prefs.read_only_mode = true;
        assert!(!state.open_create_board_note(None));
        assert!(
            state
                .add_sticky_note_to_active_board("Blocked", None)
                .is_none()
        );
        assert!(!state.open_edit_board_note("bi-sticky"));
        assert!(!state.set_board_item_note("b-guard", "bi-sticky", "Blocked"));
        state.board.select_single("bi-pub".into());
        assert!(!state.set_selected_board_items_opacity(0.5));

        let ro_png = out_dir.path().join("readonly-export.png");
        let ro_pdf = out_dir.path().join("readonly-export.pdf");
        assert!(state.export_active_board_to_path(BoardExportFormat::Png, ro_png.clone(), true));
        assert!(state.export_active_board_to_path(BoardExportFormat::Pdf, ro_pdf.clone(), true));

        // Verify exported PNG contains public blue & sticky note, and ZERO bright-red locked pixels!
        let png_bytes = std::fs::read(&ro_png).expect("read exported png");
        let decoded = image::load_from_memory(&png_bytes)
            .expect("decode exported png")
            .to_rgba8();
        let has_locked_red = decoded
            .pixels()
            .any(|p| p[0] > 200 && p[1] < 40 && p[2] < 40);
        assert!(
            !has_locked_red,
            "locked-folder item must never appear in exported PNG"
        );
        let has_public_blue = decoded
            .pixels()
            .any(|p| p[0] < 50 && p[1] > 60 && p[2] > 180);
        assert!(has_public_blue, "public card must appear in exported PNG");
        let has_sticky_yellow = decoded
            .pixels()
            .any(|p| p[0] > 235 && p[1] > 220 && p[2] > 170 && p[2] < 215);
        assert!(has_sticky_yellow, "sticky note must appear in exported PNG");

        let pdf_bytes = std::fs::read(&ro_pdf).expect("read exported pdf");
        assert!(pdf_bytes.starts_with(b"%PDF-1.4\n"));
        assert!(pdf_bytes.ends_with(b"%%EOF\n"));
    }

    #[test]
    fn offscreen_png_and_pdf_export_transforms_background_thread_scaling_and_forbidden_paths() {
        use crate::board_export::{
            MAX_EXPORT_EDGE_PX, MAX_EXPORT_PIXELS, compute_export_canvas, export_board_to_path,
            suggested_board_export_filename,
        };
        use flate2::read::ZlibDecoder;
        use image::{Rgba, RgbaImage};
        use rune::{Env, Runtime};
        use std::io::Read;
        use std::sync::atomic::AtomicUsize;

        assert_eq!(
            suggested_board_export_filename("Hero / Ref: 01?", BoardExportFormat::Png),
            "Hero Ref-01.png"
        );
        assert_eq!(
            suggested_board_export_filename("   ...  ", BoardExportFormat::Pdf),
            "moodboard.pdf"
        );

        // Oversized bounding box gracefully downscales within MAX_EXPORT_EDGE_PX and MAX_EXPORT_PIXELS.
        let huge_items = vec![
            item("far-a", -25_000.0, -10_000.0, 200.0, 200.0, 1),
            item("far-b", 25_000.0, 10_000.0, 200.0, 200.0, 2),
        ];
        let spec = compute_export_canvas(&huge_items).expect("spec");
        assert!(spec.width <= MAX_EXPORT_EDGE_PX);
        assert!(spec.height <= MAX_EXPORT_EDGE_PX);
        assert!(u64::from(spec.width) * u64::from(spec.height) <= MAX_EXPORT_PIXELS);
        assert!(spec.scale < 0.2);

        // Seed a live library + real source PNG with left=red, right=green to verify flip + grayscale.
        let (lib, lib_dir) = crate::library::tests::seeded_library("moodboard-export");
        let uploads_dir = lib.uploads_dir();
        let out_dir = tempfile::tempdir().expect("export out dir");
        let src_png = out_dir.path().join("source-card.png");
        let mut src_img = RgbaImage::new(80, 80);
        for (x, _, px) in src_img.enumerate_pixels_mut() {
            *px = if x < 40 {
                Rgba([240, 20, 20, 255])
            } else {
                Rgba([20, 220, 40, 255])
            };
        }
        src_img.save(&src_png).expect("save source png");

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = Arc::clone(&wakes);
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState::from_library(Arc::new(lib), boot);
        state.waker = Some(Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        }));
        state
            .item_media_paths
            .insert(ItemId(1), (src_png.clone(), 0));

        let mut board = Moodboard::new("b-exp", "Lighting Export", 1);
        board.background_hex = Some("#112233".into());
        board.items = vec![
            BoardItem {
                id: "bi-img".into(),
                item_id: "1".into(),
                x: 0.0,
                y: 0.0,
                width: 120.0,
                height: 120.0,
                z_index: 1,
                flip_h: true,
                grayscale: true,
                rotation_deg: 15.0,
                opacity: 0.75,
                note: Some("Rim light".into()),
                crop: None,
            },
            BoardItem {
                id: "bi-note".into(),
                item_id: BOARD_NOTE_ITEM_ID.into(),
                x: 180.0,
                y: 10.0,
                width: 220.0,
                height: 140.0,
                z_index: 2,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: Some("Key Light\nWarm rim".into()),
                crop: None,
            },
        ];
        state.board.boards = vec![board];
        state.open_board("b-exp");

        // 1. Forbidden destination inside uploads_dir is rejected without creating files or dirs.
        let forbidden_inside_uploads = uploads_dir.join("nested-forbidden").join("board.png");
        let prev_wakes = wakes.load(Ordering::SeqCst);
        assert!(state.export_active_board_to_path(
            BoardExportFormat::Png,
            forbidden_inside_uploads.clone(),
            false
        ));
        wait_for_atomic_gt(&wakes, prev_wakes);
        state.wait_for_in_flight_board_export();
        assert!(!forbidden_inside_uploads.exists());
        assert!(!forbidden_inside_uploads.parent().unwrap().exists());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Could not export moodboard"))
        );

        // Forbidden destination inside a library root is also rejected cleanly.
        let fake_lib_root = out_dir.path().join("Fake.library");
        std::fs::create_dir_all(&fake_lib_root).expect("fake library root");
        let mut snap = state
            .build_board_export_snapshot("b-exp")
            .expect("export snapshot");
        snap.forbidden_roots.push(fake_lib_root.clone());
        let forbidden_inside_lib = fake_lib_root.join("out.pdf");
        assert!(
            export_board_to_path(&snap, BoardExportFormat::Pdf, &forbidden_inside_lib, true)
                .is_err()
        );
        assert!(!forbidden_inside_lib.exists());

        // 2. Background-thread PNG export succeeds and verifies background_hex + sticky note + ink.
        let png_out = out_dir.path().join("lighting-board.png");
        let prev_wakes = wakes.load(Ordering::SeqCst);
        assert!(state.export_active_board_to_path(BoardExportFormat::Png, png_out.clone(), true));
        wait_for_atomic_gt(&wakes, prev_wakes);
        state.wait_for_in_flight_board_export();
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Exported moodboard PNG")),
            "toast: {:?}",
            state.status_toast
        );
        let png_bytes = std::fs::read(&png_out).expect("read png");
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&png_bytes)
            .expect("decode png")
            .to_rgba8();
        assert_eq!(*decoded.get_pixel(2, 2), Rgba([0x11, 0x22, 0x33, 255]));
        let has_sticky_paper = decoded
            .pixels()
            .any(|p| p[0] == 254 && p[1] == 243 && p[2] == 199);
        assert!(has_sticky_paper, "sticky note paper pixels must be present");
        let has_sticky_ink = decoded
            .pixels()
            .any(|p| p[0] < 65 && p[1] < 55 && p[2] < 35);
        assert!(
            has_sticky_ink,
            "rasterized sticky note text ink must be present"
        );

        // 3. Background-thread single-page PDF export succeeds and contains valid zlib RGB24 stream.
        let pdf_out = out_dir.path().join("lighting-board.pdf");
        let prev_wakes = wakes.load(Ordering::SeqCst);
        assert!(state.export_active_board_to_path(BoardExportFormat::Pdf, pdf_out.clone(), true));
        wait_for_atomic_gt(&wakes, prev_wakes);
        state.wait_for_in_flight_board_export();
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Exported moodboard PDF")),
            "toast: {:?}",
            state.status_toast
        );
        let pdf_bytes = std::fs::read(&pdf_out).expect("read pdf");
        assert!(pdf_bytes.starts_with(b"%PDF-1.4\n"));
        let pdf_lossy = String::from_utf8_lossy(&pdf_bytes);
        assert!(pdf_lossy.contains("/Type /Catalog"));
        assert!(pdf_lossy.contains("/Type /Page"));
        assert!(pdf_lossy.contains("/Subtype /Image"));
        assert!(pdf_lossy.contains("/Filter /FlateDecode"));
        assert!(pdf_lossy.contains("xref\n"));
        assert!(pdf_bytes.ends_with(b"%%EOF\n"));

        // Extract and decompress the Image XObject FlateDecode stream and verify pixel dimensions.
        let img_obj_start = pdf_bytes
            .windows(b"4 0 obj".len())
            .position(|w| w == b"4 0 obj")
            .expect("image object");
        let stream_marker = b"stream\n";
        let stream_pos = pdf_bytes[img_obj_start..]
            .windows(stream_marker.len())
            .position(|w| w == stream_marker)
            .expect("stream marker")
            + img_obj_start
            + stream_marker.len();
        let endstream_marker = b"\nendstream";
        let endstream_pos = pdf_bytes[stream_pos..]
            .windows(endstream_marker.len())
            .position(|w| w == endstream_marker)
            .expect("endstream marker")
            + stream_pos;
        let mut decoder = ZlibDecoder::new(&pdf_bytes[stream_pos..endstream_pos]);
        let mut rgb = Vec::new();
        decoder
            .read_to_end(&mut rgb)
            .expect("decompress PDF FlateDecode image stream");
        assert_eq!(
            rgb.len(),
            (decoded.width() as usize) * (decoded.height() as usize) * 3
        );
        assert_eq!(&rgb[0..3], &[0x11, 0x22, 0x33]);

        // 4. Toolbar Export button opens export popover with PNG and PDF buttons in Rune.
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        let (ex, ey) = rt.find("board-tool-export").expect("export toolbar button");
        rt.pointer_down(ex, ey);
        rt.pointer_up(ex, ey);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.board.export_menu_open);
        assert!(rt.presented("board-export-popover").is_some());
        assert!(rt.presented("board-export-png").is_some());
        assert!(rt.presented("board-export-pdf").is_some());

        let _ = std::fs::remove_dir_all(lib_dir);
    }

    #[test]
    fn export_renders_japanese_cjk_punctuation_shrinks_and_ellipsizes_long_notes() {
        use crate::board_export::{
            BoardExportItem, BoardExportSnapshot, TARGET_EXPORT_SCALE, composite_board_rgba,
            compute_export_canvas, fit_text_with_ellipsis, suggested_board_export_filename,
        };
        use rune::text::{FontSmoothing, TextSystem};

        // L6: 80-emoji board name is capped by UTF-8 bytes (never exceeding filesystem limits).
        let emoji_name = "🎨".repeat(80);
        let suggested = suggested_board_export_filename(&emoji_name, BoardExportFormat::Png);
        assert!(suggested.ends_with(".png"));
        assert!(
            suggested.len() <= 200,
            "filename byte length {} exceeds safe UTF-8 cap",
            suggested.len()
        );

        // H2: fit_text_with_ellipsis keeps short notes at 13pt, shrinks medium notes, and
        // ellipsizes overflowing long notes cleanly with `…`.
        let mut ts = TextSystem::default();
        ts.set_font_smoothing(FontSmoothing::Off);
        ts.begin_frame();
        let steps = &[13.0, 11.5, 10.0, 9.0, 8.0];
        let short = fit_text_with_ellipsis(&mut ts, "Short note", steps, 500.0, 2.0, 440.0, 200.0);
        assert_eq!(short.font_pt, 13.0);
        assert!(!short.ellipsized);
        assert_eq!(short.text, "Short note");

        let long_text =
            "Detailed lighting & color key reminder for character turnaround. ".repeat(14);
        let long = fit_text_with_ellipsis(&mut ts, &long_text, steps, 500.0, 2.0, 440.0, 200.0);
        assert_eq!(long.font_pt, 8.0);
        assert!(long.ellipsized);
        assert!(
            long.text.ends_with('…'),
            "expected ellipsis on overflowing note: {:?}",
            long.text
        );
        assert!(long.text.len() < long_text.len());

        // M2: small board upscales crisply toward TARGET_EXPORT_SCALE instead of staying 1x.
        let jp_note = BoardItem {
            id: "bi-jp".into(),
            item_id: BOARD_NOTE_ITEM_ID.into(),
            x: 0.0,
            y: 0.0,
            width: 240.0,
            height: 160.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: Some("撮影メモ … €\n日本語テスト".into()),
            crop: None,
        };
        let spec = compute_export_canvas(std::slice::from_ref(&jp_note)).expect("canvas spec");
        assert!(
            (spec.scale - TARGET_EXPORT_SCALE).abs() < 1e-3,
            "expected high-DPI upscale {}, got {}",
            TARGET_EXPORT_SCALE,
            spec.scale
        );

        let snap_for = |item: BoardItem| BoardExportSnapshot {
            background_hex: Some("#101014".into()),
            dark_theme: true,
            items: vec![BoardExportItem {
                item,
                media_path: None,
                label: String::new(),
                swatch: (254, 243, 199),
            }],
            live_library: None,
            locked_folders: Vec::new(),
            forbidden_roots: Vec::new(),
        };

        // H1: Japanese + punctuation renders real ink glyphs, distinct from replacement boxes.
        let (jp_img, _, _) = composite_board_rgba(&snap_for(jp_note.clone()), None).expect("jp");
        let mut tofu_note = jp_note.clone();
        tofu_note.note = Some("□□□□ □ □\n□□□□□□".into());
        let (tofu_img, _, _) = composite_board_rgba(&snap_for(tofu_note), None).expect("tofu");
        let mut empty_note = jp_note.clone();
        empty_note.note = Some(" ".into());
        let (empty_img, _, _) = composite_board_rgba(&snap_for(empty_note), None).expect("empty");

        let ink_diff = |a: &image::RgbaImage, b: &image::RgbaImage| -> usize {
            a.pixels()
                .zip(b.pixels())
                .filter(|(pa, pb)| pa != pb)
                .count()
        };
        assert!(
            ink_diff(&jp_img, &empty_img) > 200,
            "Japanese note must render visible glyph ink"
        );
        assert!(
            ink_diff(&jp_img, &tofu_img) > 200,
            "Japanese note must render real CJK glyphs, not replacement boxes"
        );

        // L1: flip_h on a sticky note must NOT horizontally mirror the text (matches desktop UI).
        let mut flipped_note = jp_note;
        flipped_note.flip_h = true;
        let (flipped_img, _, _) =
            composite_board_rgba(&snap_for(flipped_note), None).expect("flipped");
        assert_eq!(
            jp_img.as_raw(),
            flipped_img.as_raw(),
            "sticky-note text must not be mirrored when flip_h is set"
        );
    }

    #[test]
    fn export_applies_exif_orientation_6_jpeg_upright() {
        use crate::board_export::{BoardExportItem, BoardExportSnapshot, composite_board_rgba};
        use image::{ImageFormat, Rgba, RgbaImage};

        // Build a 40×20 landscape JPEG where raw top half (y < 10) is bright red and raw bottom
        // half (y >= 10) is bright blue, then inject an EXIF APP1 Orientation=6 (90° CW) header.
        // Upright (after 90° CW): width=20, height=40, LEFT half (x < 10) is blue and RIGHT half
        // (x >= 10) is red!
        let mut raw = RgbaImage::new(40, 20);
        for (_, y, px) in raw.enumerate_pixels_mut() {
            *px = if y < 10 {
                Rgba([235, 25, 25, 255])
            } else {
                Rgba([25, 65, 235, 255])
            };
        }
        let mut jpeg_buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(raw)
            .to_rgb8()
            .write_to(&mut jpeg_buf, ImageFormat::Jpeg)
            .expect("encode jpeg");
        let jpeg_plain = jpeg_buf.into_inner();
        assert_eq!(&jpeg_plain[0..2], &[0xFF, 0xD8]);

        // Minimal little-endian TIFF/EXIF APP1 segment with single IFD0 tag 0x0112 (Orientation) = 6.
        let exif_payload: [u8; 32] = [
            b'E', b'x', b'i', b'f', 0x00, 0x00, // Exif\0\0
            b'I', b'I', 0x2A, 0x00, // Little-endian TIFF magic 42
            0x08, 0x00, 0x00, 0x00, // IFD0 offset = 8
            0x01, 0x00, // 1 directory entry
            0x12, 0x01, // Tag 0x0112 (Orientation)
            0x03, 0x00, // Type SHORT (3)
            0x01, 0x00, 0x00, 0x00, // Count = 1
            0x06, 0x00, 0x00, 0x00, // Value = 6 (Rotate 90 CW)
            0x00, 0x00, 0x00, 0x00, // Next IFD = 0
        ];
        let seg_len = (exif_payload.len() + 2) as u16;
        let mut oriented_jpeg = Vec::with_capacity(jpeg_plain.len() + exif_payload.len() + 4);
        oriented_jpeg.extend_from_slice(&jpeg_plain[0..2]); // SOI
        oriented_jpeg.extend_from_slice(&[0xFF, 0xE1]); // APP1 marker
        oriented_jpeg.extend_from_slice(&seg_len.to_be_bytes());
        oriented_jpeg.extend_from_slice(&exif_payload);
        oriented_jpeg.extend_from_slice(&jpeg_plain[2..]);

        let dir = tempfile::tempdir().expect("tempdir");
        let jpeg_path = dir.path().join("orient6.jpg");
        std::fs::write(&jpeg_path, &oriented_jpeg).expect("write orient6 jpeg");

        let decoded = crate::assets::open_board_export_image(&jpeg_path).expect("decode orient6");
        assert_eq!(decoded.width(), 20);
        assert_eq!(decoded.height(), 40);

        let snap = BoardExportSnapshot {
            background_hex: Some("#000000".into()),
            dark_theme: true,
            items: vec![BoardExportItem {
                item: BoardItem {
                    id: "bi-orient".into(),
                    item_id: "1".into(),
                    x: 0.0,
                    y: 0.0,
                    width: 100.0,
                    height: 200.0,
                    z_index: 1,
                    flip_h: false,
                    grayscale: false,
                    rotation_deg: 0.0,
                    opacity: 1.0,
                    note: None,
                    crop: None,
                },
                media_path: Some(jpeg_path),
                label: "orient6".into(),
                swatch: (50, 50, 50),
            }],
            live_library: None,
            locked_folders: Vec::new(),
            forbidden_roots: Vec::new(),
        };
        let (out, spec, _) = composite_board_rgba(&snap, None).expect("composite orient6");
        let card_left_x = ((0.0 - spec.origin_x + 25.0) * spec.scale) as u32;
        let card_right_x = ((0.0 - spec.origin_x + 75.0) * spec.scale) as u32;
        let card_mid_y = ((0.0 - spec.origin_y + 100.0) * spec.scale) as u32;
        let left_px = out.get_pixel(card_left_x, card_mid_y);
        let right_px = out.get_pixel(card_right_x, card_mid_y);
        assert!(
            left_px[2] > 180 && left_px[0] < 80,
            "left half of upright orientation-6 JPEG must be blue, got {left_px:?}"
        );
        assert!(
            right_px[0] > 180 && right_px[2] < 80,
            "right half of upright orientation-6 JPEG must be red, got {right_px:?}"
        );
    }

    #[test]
    fn export_cancel_on_lock_originating_board_capture_and_stale_hydration_export() {
        use crate::board_export::{BoardExportError, export_board_to_path_cancellable};
        use crate::dialogs::Dialog;
        use phoenix_core::Folder;
        use rune::{Env, Runtime};
        use std::sync::atomic::AtomicBool;

        // 1. H4: Pre-raised cancel flag aborts without writing output or `.part` files.
        let out_dir = tempfile::tempdir().expect("out dir");
        let mut state = DesktopState::default();
        let board_a_id = state
            .create_board(Some("Board A".into()), &[ItemId(1)])
            .expect("board A");
        state.active_board_mut().unwrap().background_hex = Some("#AA1111".into());
        let snap_a = state
            .build_board_export_snapshot(&board_a_id)
            .expect("snap A");
        let cancel_flag = AtomicBool::new(true);
        let cancelled_path = out_dir.path().join("cancelled.png");
        let res = export_board_to_path_cancellable(
            &snap_a,
            BoardExportFormat::Png,
            &cancelled_path,
            true,
            Some(&cancel_flag),
        );
        assert_eq!(res, Err(BoardExportError::Cancelled));
        assert!(!cancelled_path.exists());
        assert_eq!(
            std::fs::read_dir(out_dir.path()).unwrap().count(),
            0,
            "cancelled export must leave no .part temp files"
        );

        // H4 + N1: App lock cancels an in-flight export job, suppresses its toast, and clears
        // open board note dialog state.
        let fake_progress = BoardExportProgress::new(None);
        let fake_slot: JobSlot<BoardExportOutcome> =
            Arc::new(Mutex::new(Some(BoardExportOutcome {
                export_epoch: state.board.export_epoch,
                result: Ok(BoardExportReport {
                    format: BoardExportFormat::Png,
                    path: out_dir.path().join("stale.png"),
                    size: (100, 100),
                    item_count: 1,
                }),
            })));
        state.board.export_job = Some(BoardExportJob {
            format: BoardExportFormat::Png,
            slot: fake_slot,
            progress: Arc::clone(&fake_progress),
            done: Arc::new((Mutex::new(true), Condvar::new())),
        });
        assert!(state.open_create_board_note(None));
        state.dialog_text = "Sensitive draft note".to_string();
        assert_eq!(state.dialog, Some(Dialog::EditBoardNote));

        state.engage_lock_for_tests();
        assert!(
            fake_progress.cancel.load(Ordering::SeqCst),
            "app lock must raise board export cancel flag"
        );
        assert!(state.board.export_job.is_none());
        assert!(state.board.dialog_note_target.is_none());
        assert!(state.dialog_text.is_empty());
        assert!(!state.drain_board_export());
        assert!(state.status_toast.is_none());

        // 2. M1: Opening save dialog on Board A, then switching to Board B before resolving,
        // exports Board A (not Board B); deleting Board A before resolving aborts cleanly.
        let mut s2 = DesktopState::default();
        let id_a = s2
            .create_board(Some("Crimson Board".into()), &[ItemId(1)])
            .expect("A");
        s2.active_board_mut().unwrap().background_hex = Some("#AA1111".into());
        let id_b = s2
            .create_board(Some("Emerald Board".into()), &[ItemId(2)])
            .expect("B");
        s2.active_board_mut().unwrap().background_hex = Some("#11AA11".into());
        s2.open_board(&id_a);

        let mut rt = Runtime::new(
            s2,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        // Open export popover -> click PNG to queue save_file dialog for Board A.
        let (ex, ey) = rt.find("board-tool-export").expect("export button");
        rt.pointer_down(ex, ey);
        rt.pointer_up(ex, ey);
        rt.frame(0.0);
        let (px, py) = rt.find("board-export-png").expect("export png button");
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(0.0);
        assert!(rt.file_dialog().is_some());

        // Switch active board to Board B while the native save dialog is open!
        rt.state.open_board(&id_b);
        assert_eq!(
            rt.state.board.active_board_id.as_deref(),
            Some(id_b.as_str())
        );

        let switched_out = out_dir.path().join("still-board-a.png");
        rt.resolve_file_dialog(Some(switched_out.clone()))
            .expect("resolve switched dialog");
        rt.frame(0.0);
        let decoded = image::open(&switched_out)
            .expect("open board A export")
            .to_rgba8();
        assert_eq!(
            *decoded.get_pixel(2, 2),
            image::Rgba([0xAA, 0x11, 0x11, 255]),
            "must export originating Board A even after switching to Board B"
        );

        // Now queue save dialog for Board B, delete Board B while dialog is open, then resolve.
        let (ex, ey) = rt.find("board-tool-export").expect("export button");
        rt.pointer_down(ex, ey);
        rt.pointer_up(ex, ey);
        rt.frame(0.0);
        let (px, py) = rt.find("board-export-png").expect("export png button");
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(0.0);
        assert!(rt.file_dialog().is_some());
        assert!(rt.state.delete_board(&id_b));

        let deleted_out = out_dir.path().join("deleted-board-b.png");
        rt.resolve_file_dialog(Some(deleted_out.clone()))
            .expect("resolve deleted dialog");
        rt.frame(0.0);
        assert!(
            !deleted_out.exists(),
            "deleting originating board while save dialog is open must abort export"
        );
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("deleted"))
        );

        // 3. M3: Stale hydration with locked folders still exports unlocked items via worker
        // SQLite recheck while excluding locked items.
        let (lib, lib_dir) = crate::library::tests::seeded_library("moodboard-stale-export");
        let boot = lib.bootstrap().expect("bootstrap");
        let mut s3 = DesktopState::from_library(Arc::new(lib), boot);
        // Add a locked folder (Vault) that item 1 is NOT in, while item_meta_cache is purged/stale.
        s3.folders.push(Folder {
            id: FolderId(999),
            eagle_id: None,
            parent_id: None,
            name: "Vault".into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 99,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: Some(r#"{"password":"vault-pass"}"#.into()),
        });
        let mut b3 = Moodboard::new("b-stale", "Stale Hydration", 1);
        b3.items.push(BoardItem {
            id: "bi-1".into(),
            item_id: "1".into(),
            x: 0.0,
            y: 0.0,
            width: 120.0,
            height: 120.0,
            z_index: 1,
            flip_h: false,
            grayscale: false,
            rotation_deg: 0.0,
            opacity: 1.0,
            note: None,
            crop: None,
        });
        s3.board.boards = vec![b3];
        s3.board.active_board_id = Some("b-stale".into());
        s3.active_view = ActiveView::Board;
        // Force stale/unhydrated metadata cache (`hydrated_generation != meta_generation`).
        s3.purge_board_item_cache();
        assert_ne!(s3.board.hydrated_generation, s3.board.meta_generation);

        let stale_out = out_dir.path().join("stale-hydration-unlocked.png");
        assert!(
            s3.export_active_board_to_path(BoardExportFormat::Png, stale_out.clone(), true),
            "export must not silently drop unlocked cards when metadata hydration is stale"
        );
        assert!(stale_out.exists());

        let _ = std::fs::remove_dir_all(lib_dir);
    }

    #[test]
    fn opacity_slider_drag_single_undo_mixed_step_popover_close_deleted_card_and_shift_enter() {
        use crate::dialogs::{Dialog, dialog_key_action};
        use rune::{Env, Key, KeyEvent, Mods, Runtime};

        let mut state = DesktopState::default();
        let board_id = state
            .create_board(Some("Opacity & Notes".into()), &[ItemId(1), ItemId(2)])
            .expect("board");
        let id_a = state.active_board().unwrap().items[0].id.clone();
        let id_b = state.active_board().unwrap().items[1].id.clone();

        // L2: Stepping opacity on mixed selection preserves per-card relative differences.
        {
            let b = state.active_board_mut().unwrap();
            b.items[0].opacity = 0.40;
            b.items[1].opacity = 0.80;
        }
        state.board.select_single(id_a.clone());
        state.board.toggle_selected(id_b.clone());
        assert!(state.step_selected_board_items_opacity(0.10));
        assert!((state.active_board().unwrap().items[0].opacity - 0.50).abs() < 1e-3);
        assert!((state.active_board().unwrap().items[1].opacity - 0.90).abs() < 1e-3);
        assert!(state.undo_last_edit());
        assert!((state.active_board().unwrap().items[0].opacity - 0.40).abs() < 1e-3);
        assert!((state.active_board().unwrap().items[1].opacity - 0.80).abs() < 1e-3);

        // N2 + real opacity slider drag: clicking thumb at 10% stays at 10% (no jump to 13%),
        // and dragging across multiple moves produces ONE undo step.
        state.board.select_single(id_a.clone());
        assert!(state.set_selected_board_items_opacity(0.10));
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let (ox, oy) = rt.find("board-tool-opacity").expect("opacity btn");
        rt.pointer_down(ox, oy);
        rt.pointer_up(ox, oy);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.board.opacity_menu_open);

        let (slider_rect, _) = rt
            .presented("board-opacity-slider")
            .expect("opacity slider");
        let mid_y = slider_rect[1] + slider_rect[3] * 0.5;
        let thumb_center_min_x = slider_rect[0] + OPACITY_THUMB_SIZE * 0.5;
        let thumb_center_max_x = slider_rect[0] + OPACITY_RAIL_WIDTH - OPACITY_THUMB_SIZE * 0.5;

        // N2: Pressing directly on the 10% thumb center keeps opacity at 0.10 (no jump to 0.13).
        rt.pointer_down(thumb_center_min_x, mid_y);
        rt.frame(0.0);
        assert!(
            (rt.state.active_board().unwrap().items[0].opacity - 0.10).abs() < 1e-3,
            "clicking thumb at 10% jumped to {}",
            rt.state.active_board().unwrap().items[0].opacity
        );

        // Drag through several intermediate positions to 100%, then release.
        rt.pointer_move(slider_rect[0] + OPACITY_RAIL_WIDTH * 0.35, mid_y);
        rt.frame(0.0);
        rt.pointer_move(slider_rect[0] + OPACITY_RAIL_WIDTH * 0.70, mid_y);
        rt.frame(0.0);
        rt.pointer_move(thumb_center_max_x, mid_y);
        rt.frame(0.0);
        rt.pointer_up(thumb_center_max_x, mid_y);
        rt.frame(0.0);
        assert!((rt.state.active_board().unwrap().items[0].opacity - 1.0).abs() < 1e-3);

        // A single Undo returns directly to 0.10 (proving the whole drag recorded ONE undo step).
        assert!(rt.state.undo_last_edit());
        assert!(
            (rt.state.active_board().unwrap().items[0].opacity - 0.10).abs() < 1e-3,
            "slider drag should coalesce into a single undo step"
        );

        // L3: Removing the selected card (emptying selection) closes opacity_menu_open cleanly.
        assert!(rt.state.board.opacity_menu_open);
        assert!(rt.state.remove_selected_board_item());
        assert!(!rt.state.board.has_selection());
        assert!(
            !rt.state.board.opacity_menu_open,
            "emptying selection must close opacity popover"
        );

        // Shift+Enter in Dialog::EditBoardNote returns false (lets Rune insert newline), while
        // plain Enter confirms.
        assert!(rt.state.open_edit_board_note(&id_b));
        assert_eq!(rt.state.dialog, Some(Dialog::EditBoardNote));
        rt.state.dialog_text = "Line one".to_string();
        let shift_enter = KeyEvent {
            key: Key::Enter,
            mods: Mods {
                shift: true,
                ..Mods::default()
            },
        };
        assert!(
            !dialog_key_action(&mut rt.state, &shift_enter),
            "Shift+Enter must not submit Dialog::EditBoardNote"
        );
        assert_eq!(rt.state.dialog, Some(Dialog::EditBoardNote));

        // L5: If the target card is concurrently removed by sync while Dialog::EditBoardNote is
        // open, confirming shows a toast and preserves the user's typed text.
        rt.state.dialog_text = "Unsaved precious note".to_string();
        rt.state
            .board
            .boards
            .iter_mut()
            .find(|b| b.id == board_id)
            .unwrap()
            .items
            .retain(|it| it.id != id_b);
        let plain_enter = KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        };
        assert!(dialog_key_action(&mut rt.state, &plain_enter));
        assert_eq!(
            rt.state.dialog,
            Some(Dialog::EditBoardNote),
            "dialog should stay open so user can recover typed text"
        );
        assert_eq!(rt.state.dialog_text, "Unsaved precious note");
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("removed"))
        );
    }

    #[test]
    fn library_switch_cancels_running_board_export() {
        let (lib1, dir1) = crate::library::tests::seeded_library("moodboard-switch-cancel-1");
        let (lib2, dir2) = crate::library::tests::seeded_library("moodboard-switch-cancel-2");
        let lib2_db = lib2.db_path.clone();
        let boot1 = lib1.bootstrap().expect("boot1");
        let boot2 = lib2.bootstrap().expect("boot2");
        let mut state = DesktopState::from_library(Arc::new(lib1), boot1);

        // 1. `begin_library_switch` raises the running board export cancel flag immediately.
        let progress_begin = BoardExportProgress::new(None);
        let slot_begin: JobSlot<BoardExportOutcome> = Arc::new(Mutex::new(None));
        state.board.export_job = Some(BoardExportJob {
            format: BoardExportFormat::Png,
            slot: slot_begin,
            progress: Arc::clone(&progress_begin),
            done: Arc::new((Mutex::new(false), Condvar::new())),
        });
        state.begin_library_switch(lib2_db);
        assert!(
            progress_begin.cancel.load(Ordering::SeqCst),
            "begin_library_switch must raise the board export cancel flag"
        );
        assert!(state.board.export_job.is_none());

        // 2. `install_library` raises the running board export cancel flag before swapping in
        // the new library state and suppresses any completion toast.
        let progress_install = BoardExportProgress::new(None);
        let slot_install: JobSlot<BoardExportOutcome> =
            Arc::new(Mutex::new(Some(BoardExportOutcome {
                export_epoch: state.board.export_epoch,
                result: Ok(BoardExportReport {
                    format: BoardExportFormat::Png,
                    path: dir1.join("stale.png"),
                    size: (100, 100),
                    item_count: 1,
                }),
            })));
        state.board.export_job = Some(BoardExportJob {
            format: BoardExportFormat::Png,
            slot: slot_install,
            progress: Arc::clone(&progress_install),
            done: Arc::new((Mutex::new(true), Condvar::new())),
        });
        state.status_toast = None;
        state.install_library(Arc::new(lib2), boot2);
        assert!(
            progress_install.cancel.load(Ordering::SeqCst),
            "install_library must raise the board export cancel flag before replacing state"
        );
        assert!(state.board.export_job.is_none());
        assert!(!state.drain_board_export());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_none_or(|t| !t.contains("Exported moodboard"))
        );

        let _ = std::fs::remove_dir_all(dir1);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn flush_dirty_boards_save_during_active_drag_drains_in_flight_autosave_and_persists_latest() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = Arc::clone(&wakes);
        let mut state = DesktopState {
            waker: Some(Arc::new(move || {
                wakes_clone.fetch_add(1, Ordering::SeqCst);
            })),
            ..DesktopState::default()
        };
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let board_id = state
            .create_board(Some("Drag Flush".into()), &[ItemId(1)])
            .expect("board");
        let item_id = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(item_id.clone());

        // Edit #1: flip horizontally and dispatch debounced background autosave.
        assert!(state.toggle_selected_board_item_flip_h());
        let prev_wakes = wakes.load(Ordering::SeqCst);
        state.board.dirty_since_s = Some(crate::tap_debounce::mono_s() - 1.0);
        assert!(state.poll_board_autosave());
        wait_for_atomic_gt(&wakes, prev_wakes);

        // Edit #2 while edit #1's autosave has finished on disk but hasn't drained yet.
        assert!(state.toggle_selected_board_item_grayscale());
        state.status_toast = None;

        // Start an active pointer drag: per-frame `drain_board_autosave()` MUST defer.
        let snap = state.active_board().unwrap().items.clone();
        state.board.drag = Some(BoardDrag::MoveItems {
            items: HashMap::from([(item_id, (snap[0].x, snap[0].y))]),
            before_snapshot: snap,
        });
        assert!(
            !state.drain_board_autosave(),
            "per-frame drain_board_autosave must defer while a drag is active"
        );

        // Lifecycle flush (quit / library switch) during active drag MUST wait/drain the
        // in-flight autosave unconditionally so edit #2 persists cleanly against the updated base.
        assert!(
            state.flush_dirty_boards_save(),
            "flush_dirty_boards_save must succeed during active drag without stale-base conflict"
        );
        assert!(
            state.status_toast.is_none(),
            "unexpected error toast on flush: {:?}",
            state.status_toast
        );
        let disk = load_boards(dir.path()).expect("load boards.json");
        let saved = disk.iter().find(|b| b.id == board_id).expect("saved board");
        assert!(saved.items[0].flip_h, "first edit must be persisted");
        assert!(
            saved.items[0].grayscale,
            "second edit must be persisted without being lost to a stale base"
        );
    }

    #[test]
    fn failed_board_save_arms_backoff_retry_and_read_only_toggle_flushes_dirty_boards() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let board_id = state
            .create_board(Some("Retry Board".into()), &[ItemId(1)])
            .expect("board");
        let item_id = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(item_id);

        // Make a dirty edit and toggle Read-Only Mode: dirty board must flush BEFORE read-only locks writes.
        assert!(state.toggle_selected_board_item_flip_h());
        assert!(!state.board.dirty_board_ids.is_empty());
        state.toggle_read_only_mode();
        assert!(state.prefs.read_only_mode);
        assert!(state.board.dirty_board_ids.is_empty());
        let disk = load_boards(dir.path()).expect("load boards");
        assert!(
            disk.iter()
                .find(|b| b.id == board_id)
                .expect("saved board")
                .items[0]
                .flip_h
        );

        // Re-enable writes, simulate a failed save target (file where dir expected) to verify retry backoff.
        state.toggle_read_only_mode();
        assert!(!state.prefs.read_only_mode);
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        state.board.data_dir_override = Some(blocker);
        assert!(state.toggle_selected_board_item_grayscale());
        assert!(!state.flush_dirty_boards_save());
        assert_eq!(state.board.autosave_retry_count, 1);
        assert!(state.board.dirty_since_s.is_some());
        assert!(state.board.autosave_retry_after_s.is_some());
        assert!(
            !state.poll_board_autosave(),
            "backoff window must delay immediate retry"
        );
    }

    #[test]
    fn board_save_snapshots_always_advance_updated_at_ms_past_disk_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let board_id = state
            .create_board(Some("Monotonic Stamp".into()), &[ItemId(1)])
            .expect("board");

        // Simulate a mobile save with a newer clock/timestamp on disk while desktop holds an older stamp.
        let future_stamp = now_epoch_ms() + 60_000;
        mutate_boards(dir.path(), |boards| {
            let b = boards.iter_mut().find(|b| b.id == board_id).unwrap();
            b.name = "Renamed on Mobile".into();
            b.updated_at_ms = future_stamp;
            Ok(())
        })
        .unwrap();

        let board = state
            .board
            .boards
            .iter()
            .find(|b| b.id == board_id)
            .unwrap()
            .clone();
        let snap = BoardSaveSnapshot {
            id: board.id.clone(),
            created_at_ms: board.created_at_ms,
            epoch: 1,
            items: board.items.clone(),
            pending_item_base: None,
            viewport_x: 42.0,
            viewport_y: 24.0,
            viewport_zoom: 1.5,
            updated_at_ms: future_stamp - 5_000,
        };
        let merged = DesktopState::run_boards_save_snapshots(dir.path(), &[snap]).unwrap();
        let saved = merged.iter().find(|b| b.id == board_id).unwrap();
        assert_eq!(saved.name, "Renamed on Mobile");
        assert_eq!(saved.viewport_x, 42.0);
        assert_eq!(
            saved.updated_at_ms,
            future_stamp + 1,
            "merged save must strictly advance updated_at_ms past disk timestamp"
        );
    }

    #[test]
    fn autosave_retry_cap_reset_and_read_only_abort_on_flush_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DesktopState::default();
        state.board.data_dir_override = Some(dir.path().to_path_buf());
        let _board_id = state
            .create_board(Some("Cap Board".into()), &[ItemId(1)])
            .expect("board");
        let item_id = state.active_board().unwrap().items[0].id.clone();
        state.board.select_single(item_id);

        // Make the save target unwritable (a regular file instead of a directory).
        let blocker = dir.path().join("unwritable");
        std::fs::write(&blocker, b"x").unwrap();
        state.board.data_dir_override = Some(blocker);
        assert!(state.toggle_selected_board_item_flip_h());
        assert!(!state.board.dirty_board_ids.is_empty());

        // 1. Enabling Read-Only Mode MUST abort when flush_dirty_boards_save fails, keeping
        // read_only_mode == false and preserving the failure toast.
        state.toggle_read_only_mode();
        assert!(
            !state.prefs.read_only_mode,
            "Read-Only Mode must not enable if dirty moodboard flush fails"
        );
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Could not save moodboards")),
            "expected failure toast to be preserved, got {:?}",
            state.status_toast
        );
        assert_eq!(state.board.autosave_retry_count, 1);

        // 2. Repeated retries stop arming after MAX_BOARD_AUTOSAVE_RETRIES (6), while keeping
        // dirty_board_ids intact for the next user edit or manual save.
        for _ in 0..10 {
            state.arm_board_autosave_retry();
        }
        assert_eq!(state.board.autosave_retry_count, 6);
        assert!(
            state.board.dirty_since_s.is_none(),
            "capped retries must stop background polling"
        );
        assert!(state.board.autosave_retry_after_s.is_none());
        assert!(
            !state.board.dirty_board_ids.is_empty(),
            "dirty_board_ids stay intact for future edit/manual save"
        );

        // 3. A new user edit resets autosave_retry_count and re-arms autosave.
        state.mark_boards_dirty();
        assert_eq!(state.board.autosave_retry_count, 0);
        assert!(state.board.dirty_since_s.is_some());

        // 4. Library switch (reset_board_store_state) resets retry state cleanly.
        state.arm_board_autosave_retry();
        assert!(state.board.autosave_retry_count > 0);
        assert!(state.board.autosave_retry_after_s.is_some());
        state.reset_board_store_state();
        assert_eq!(state.board.autosave_retry_count, 0);
        assert!(state.board.autosave_retry_after_s.is_none());
    }

    #[test]
    fn export_progress_cancel_duplicate_guard_and_reveal_toast() {
        use crate::board_export::BOARD_EXPORT_STAGE_RENDERING;
        use crate::state::TOAST_UNDO_S;
        use rune::{Env, Runtime};

        let out_dir = tempfile::tempdir().expect("out dir");
        let mut state = DesktopState::default();
        let _board_id = state
            .create_board(Some("Ref Sheet".into()), &[ItemId(1), ItemId(2)])
            .expect("board");

        // Install a simulated in-flight export job at 1/2 cards.
        let progress = BoardExportProgress::new(None);
        progress.set_stage(BOARD_EXPORT_STAGE_RENDERING, 1, 2);
        let slot: JobSlot<BoardExportOutcome> = Arc::new(Mutex::new(None));
        state.board.export_job = Some(BoardExportJob {
            format: BoardExportFormat::Png,
            slot: Arc::clone(&slot),
            progress: Arc::clone(&progress),
            done: Arc::new((Mutex::new(false), Condvar::new())),
        });
        state.board.export_menu_open = true;

        // 1. In the board canvas view: export popover disables PNG/PDF buttons, shows status and
        // Cancel Export, and clicking PNG does NOT open a second save dialog.
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                let mut layer = col()
                    .w_full()
                    .h_full()
                    .child(board_canvas_view(s, &theme, cx));
                if let Some(chip) = crate::actions_ui::busy_chip(s, &theme, 0.0, 1200.0, 90.0) {
                    layer = layer.child(chip);
                }
                layer
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        assert!(rt.presented("board-export-popover").is_some());
        assert!(rt.presented("board-export-status").is_some());
        assert!(rt.presented("board-export-cancel").is_some());
        assert!(rt.presented("board-export-busy").is_some());
        assert!(rt.presented("board-export-busy-text").is_some());
        assert!(rt.presented("board-export-busy-cancel").is_some());

        // Clicking disabled PNG button must not queue a duplicate save dialog.
        let (px, py) = rt.find("board-export-png").expect("png btn");
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(0.0);
        assert!(
            rt.file_dialog().is_none(),
            "duplicate save dialog must not open while an export is active"
        );

        // Also works alongside a running batch action in `busy_chip`.
        rt.state.actions.running = true;
        rt.state.actions.run_label = "Tagging".to_string();
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("actions-busy").is_some());
        assert!(rt.presented("board-export-busy").is_some());
        rt.state.actions.running = false;
        rt.invalidate();
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        // 2. Clicking Cancel in the global busy chip marks user cancel ("Stopping…") without
        // dropping the job prematurely; draining Cancelled then shows "Export cancelled".
        let (cx_btn, cy_btn) = rt
            .find("board-export-busy-cancel")
            .expect("busy cancel btn");
        rt.pointer_down(cx_btn, cy_btn);
        rt.pointer_up(cx_btn, cy_btn);
        rt.frame(0.0);
        assert!(progress.is_cancelled());
        assert!(progress.user_cancelled.load(Ordering::Acquire));
        assert!(rt.state.board.is_exporting());
        assert_eq!(
            rt.state.board.export_status_chip(),
            Some(("Exporting PNG · 1/2 cards".to_string(), true))
        );

        *slot.lock().unwrap() = Some(BoardExportOutcome {
            export_epoch: rt.state.board.export_epoch,
            result: Err(BoardExportError::Cancelled),
        });
        assert!(rt.state.drain_board_export());
        assert!(!rt.state.board.is_exporting());
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Export cancelled"),
            "user cancellation must surface a brief Export cancelled toast"
        );

        // 3. Completion outcome formats concise filename + dimensions and attaches Reveal path
        // with TOAST_UNDO_S (6s) TTL, rendering `status-toast-reveal` in the app shell.
        let exported_file = out_dir.path().join("Ref Sheet.png");
        std::fs::write(&exported_file, b"png").expect("write dummy file");
        let mut s = rt.state;
        s.apply_board_export_outcome(
            Ok(BoardExportReport {
                format: BoardExportFormat::Png,
                path: exported_file.clone(),
                size: (1920, 1080),
                item_count: 2,
            }),
            false,
        );
        let toast = s.status_toast.clone().expect("completion toast");
        assert!(toast.contains("Exported moodboard PNG"), "toast: {toast}");
        assert!(toast.contains("1920 × 1080"), "toast: {toast}");
        assert!(toast.contains("Ref Sheet.png"), "toast: {toast}");
        assert!(
            !toast.contains(&out_dir.path().display().to_string()),
            "toast should show concise filename without raw parent directory clutter: {toast}"
        );
        assert_eq!(s.toast_reveal_target(), Some(&exported_file));

        // Stays visible past TOAST_NORMAL_S (2s) and expires at TOAST_UNDO_S (6s).
        s.tick_status_toast(10.0);
        assert!(!s.tick_status_toast(13.5));
        assert!(s.status_toast.is_some());
        assert_eq!(s.toast_reveal_target(), Some(&exported_file));

        // Render full app view to verify `status-toast-reveal` pill is presented.
        let mut app_rt = Runtime::new(
            s,
            |st: &DesktopState, cx: &mut Cx<DesktopState>| crate::view(st, cx),
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        app_rt.frame(0.0);
        app_rt.frame(1.0 / 60.0);
        assert!(
            app_rt.presented("status-toast-reveal").is_some(),
            "completion toast must present a 1-click Reveal pill"
        );

        // Expiry clears both toast and reveal target.
        assert!(app_rt.state.tick_status_toast(10.0 + TOAST_UNDO_S + 0.1));
        assert!(app_rt.state.status_toast.is_none());
        assert!(app_rt.state.toast_reveal_target().is_none());

        // App lock and library switch clear pending reveal target cleanly.
        app_rt.state.toast_with_reveal(
            "Exported moodboard PNG (100 × 100) — a.png".into(),
            exported_file.clone(),
        );
        assert_eq!(app_rt.state.toast_reveal_target(), Some(&exported_file));
        app_rt.state.engage_lock_for_tests();
        assert!(app_rt.state.toast_reveal_target().is_none());
        assert!(app_rt.state.status_toast.is_none());
    }

    #[test]
    fn board_drag_map_binary_search_lock_and_z_order_cache() {
        use phoenix_core::Folder;
        use rune::{Env, Runtime};

        let mut state = crate::demo_state(true, ActiveView::Board);
        let board_id = state
            .create_board(Some("Dense 500".into()), &[])
            .expect("board");

        let (item0_id, item0_folder) = (1u32..=200)
            .find_map(|id| {
                state
                    .store
                    .get_by_id(ItemId(id))
                    .and_then(|s| s.folders.first().copied().map(|f| (s.id, f)))
            })
            .expect("demo store has at least one item in a folder");

        // Build a 499-item board (leaving 1 slot below MAX_ITEMS_PER_BOARD for the add-note check)
        // with descending z_index values to test sorting + cache + O(1) drag on 200 selected cards.
        {
            let board = state.active_board_mut().unwrap();
            for i in 0..499usize {
                let mut it = BoardItem {
                    id: format!("bi-{i}"),
                    item_id: BOARD_NOTE_ITEM_ID.to_string(),
                    x: (i % 25) as f32 * 140.0,
                    y: (i / 25) as f32 * 120.0,
                    width: 120.0,
                    height: 90.0,
                    z_index: (499 - i) as i32,
                    flip_h: false,
                    grayscale: false,
                    rotation_deg: 0.0,
                    opacity: 0.5 + (i % 5) as f32 * 0.1,
                    note: Some(format!("Card {i}")),
                    crop: None,
                };
                if i == 0 {
                    // Attach item 0 to a demo library item so we can test binary-search folder locking.
                    it.item_id = item0_id.0.to_string();
                    it.note = None;
                }
                board.items.push(it);
            }
        }
        state.board.bump_structural_revision();

        // 1. Binary-search lock check against a sorted `locked_folders` slice (both `store` and
        // `item_meta_cache` lookup paths).
        let item0 = state.active_board().unwrap().items[0].clone();
        let sorted_locks = vec![
            FolderId(item0_folder.0.saturating_sub(10)),
            item0_folder,
            FolderId(item0_folder.0 + 10),
        ];
        assert!(state.board_item_is_locked(&item0, &sorted_locks));
        assert!(!state.board_item_is_locked(
            &item0,
            &[
                FolderId(item0_folder.0.saturating_sub(10)),
                FolderId(item0_folder.0 + 10),
            ]
        ));
        state.board.item_meta_cache.insert(
            item0.item_id.clone(),
            ResolvedBoardItem {
                local_id: Some(item0_id),
                name: "Cached".into(),
                ext: "png".into(),
                natural_w: 100,
                natural_h: 100,
                folders: vec![item0_folder],
                media_path: None,
                swatch: None,
            },
        );
        assert!(state.board_item_is_locked(&item0, &sorted_locks));
        state.board.item_meta_cache.remove(&item0.item_id);
        let sticky_item = state.active_board().unwrap().items[1].clone();
        assert!(!state.board_item_is_locked(&sticky_item, &sorted_locks));

        // 2. O(1) map-backed MoveItems & AdjustOpacity drag + cancel on 200 selected cards.
        let before_items = state.active_board().unwrap().items.clone();
        let move_map: HashMap<String, (f32, f32)> = before_items[..200]
            .iter()
            .map(|it| (it.id.clone(), (it.x, it.y)))
            .collect();
        state.board.drag = Some(BoardDrag::MoveItems {
            items: move_map,
            before_snapshot: before_items.clone(),
        });
        for it in &mut state.active_board_mut().unwrap().items[..200] {
            it.x += 45.0;
            it.y -= 30.0;
        }
        assert!(state.cancel_active_board_drag());
        assert_eq!(state.active_board().unwrap().items, before_items);

        let opacity_map: HashMap<String, f32> = before_items[..200]
            .iter()
            .map(|it| (it.id.clone(), it.opacity))
            .collect();
        state.board.drag = Some(BoardDrag::AdjustOpacity {
            items: opacity_map,
            before_snapshot: before_items.clone(),
        });
        for it in &mut state.active_board_mut().unwrap().items[..200] {
            it.opacity = 0.25;
        }
        assert!(state.cancel_active_board_drag());
        assert_eq!(state.active_board().unwrap().items, before_items);

        // 3. Z-order cache stays hot across pan, zoom, drag, and selection frames, and rebuilds on
        // structural/z-order, metadata, or lock changes.
        thread_local! {
            static VIEW_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        VIEW_CALLS.with(|c| c.set(0));
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                VIEW_CALLS.with(|c| c.set(c.get() + 1));
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert_eq!(VIEW_CALLS.with(std::cell::Cell::get), 1);
        assert_eq!(
            rt.state.board.visible_order_rebuild_count(),
            1,
            "first frame populates visible z-order cache once"
        );

        // Pan, zoom, select, and redraw 3 times -> view runs every time with ZERO cache rebuilds!
        rt.state.active_board_mut().unwrap().viewport_x += 120.0;
        rt.invalidate();
        rt.frame(0.0);
        rt.state.active_board_mut().unwrap().viewport_y -= 60.0;
        rt.state.zoom_active_board_by(1.25, None);
        rt.invalidate();
        rt.frame(1.0 / 60.0);
        rt.state.board.select_single("bi-10".into());
        rt.invalidate();
        rt.frame(2.0 / 60.0);
        assert_eq!(
            VIEW_CALLS.with(std::cell::Cell::get),
            4,
            "board_canvas_view must have executed on every invalidated frame"
        );
        assert_eq!(
            rt.state.board.visible_order_rebuild_count(),
            1,
            "pan/zoom/selection redraws must reuse cached z-order without re-sorting"
        );

        // Reordering z-index invalidates cache and rebuilds once.
        assert!(rt.state.bring_selected_board_items_to_front());
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(rt.state.board.visible_order_rebuild_count(), 2);

        // Adding a sticky note invalidates cache and rebuilds once.
        assert!(
            rt.state
                .add_sticky_note_to_active_board("New", None)
                .is_some()
        );
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(rt.state.board.visible_order_rebuild_count(), 3);

        // Metadata generation bump invalidates cache.
        rt.state.invalidate_board_item_metadata_only();
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(rt.state.board.visible_order_rebuild_count(), 4);

        // Locking item 0's folder invalidates cache and hides item 0.
        if let Some(folder) = rt.state.folders.iter_mut().find(|f| f.id == item0_folder) {
            folder.eagle_extra_json = Some(r#"{"password":"secret"}"#.into());
        } else {
            rt.state.folders.push(Folder {
                id: item0_folder,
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
        }
        rt.state.touch_folder_tree();
        rt.state.lock_epoch = rt.state.lock_epoch.wrapping_add(1);
        rt.invalidate();
        rt.frame(0.0);
        assert_eq!(rt.state.board.visible_order_rebuild_count(), 5);
        assert_eq!(
            rt.state.board.visible_order_cache.borrow().indices.len(),
            499, // 499 original + 1 added sticky note - 1 locked item0 = 499
            "locked item 0 must be excluded from cached visible z-order"
        );
        assert!(
            !rt.state
                .board
                .visible_order_cache
                .borrow()
                .indices
                .contains(&0)
        );
        let _ = board_id;
    }

    #[test]
    fn crop_handle_drag_maps_flip_h_and_rotation_and_round_trips_world_bounds() {
        // 1. Round-trip between cropped card rect and uncropped full rect across flip_h & rotations.
        let crop = CropRect {
            x: CROP_UNIT / 4,
            y: CROP_UNIT / 8,
            w: CROP_UNIT / 2,
            h: (CROP_UNIT * 3) / 4,
        };
        let full = (100.0_f32, 200.0_f32, 400.0_f32, 200.0_f32);
        for flip_h in [false, true] {
            for rot in [0.0_f32, 90.0, 180.0, 270.0, 37.5] {
                let (cx, cy, cw, ch) = cropped_world_rect(full, Some(crop), flip_h, rot);
                let mut card = item("c", cx, cy, cw, ch, 1);
                card.crop = Some(crop);
                card.flip_h = flip_h;
                card.rotation_deg = rot;
                let restored = uncropped_world_rect(&card);
                assert!(
                    (restored.0 - full.0).abs() < 1e-2
                        && (restored.1 - full.1).abs() < 1e-2
                        && (restored.2 - full.2).abs() < 1e-2
                        && (restored.3 - full.3).abs() < 1e-2,
                    "round-trip failed for flip_h={flip_h}, rot={rot}: expected {full:?}, got {restored:?}"
                );
            }
        }

        // 2. Dragging West handle rightward by 25% of full width:
        //    - unflipped: trims left 25% of source -> x = 0.25, w = 0.75
        //    - flipped (`flip_h = true`): trims visual left 25% = source RIGHT 25% -> x = 0, w = 0.75
        let unflipped = apply_crop_handle_drag(
            CropRect::FULL,
            CropHandle::W,
            100.0,
            0.0,
            400.0,
            200.0,
            false,
            0.0,
        );
        assert_eq!(
            unflipped,
            CropRect {
                x: CROP_UNIT / 4,
                y: 0,
                w: (CROP_UNIT * 3) / 4,
                h: CROP_UNIT,
            }
        );

        let flipped = apply_crop_handle_drag(
            CropRect::FULL,
            CropHandle::W,
            100.0,
            0.0,
            400.0,
            200.0,
            true,
            0.0,
        );
        assert_eq!(
            flipped,
            CropRect {
                x: 0,
                y: 0,
                w: (CROP_UNIT * 3) / 4,
                h: CROP_UNIT,
            }
        );
        assert_eq!(
            flipped.to_oriented(0, true),
            CropRect {
                x: CROP_UNIT / 4,
                y: 0,
                w: (CROP_UNIT * 3) / 4,
                h: CROP_UNIT,
            }
        );

        // 3. Rotation projection: when rotated 90° CW, screen-down (+Y) maps to card-local +X.
        //    Dragging East handle upward on screen (dy = -100 on 400px card) trims 25% from East.
        let rotated_e = apply_crop_handle_drag(
            CropRect::FULL,
            CropHandle::E,
            0.0,
            -100.0,
            400.0,
            200.0,
            false,
            90.0,
        );
        assert_eq!(
            rotated_e,
            CropRect {
                x: 0,
                y: 0,
                w: (CROP_UNIT * 3) / 4,
                h: CROP_UNIT,
            }
        );

        // 4. Move handle slides crop box without resizing and clamps inside CROP_UNIT.
        let half = CropRect {
            x: 0,
            y: 0,
            w: CROP_UNIT / 2,
            h: CROP_UNIT / 2,
        };
        let moved = apply_crop_handle_drag(
            half,
            CropHandle::Move,
            300.0,
            200.0,
            400.0,
            200.0,
            false,
            0.0,
        );
        assert_eq!(
            moved,
            CropRect {
                x: CROP_UNIT / 2,
                y: CROP_UNIT / 2,
                w: CROP_UNIT / 2,
                h: CROP_UNIT / 2,
            }
        );
    }

    #[test]
    fn inline_crop_session_commit_cancel_reset_undo_guards_and_lifecycle() {
        use rune::{Env, Mods, Runtime};

        let mut state = crate::demo_state(true, ActiveView::Board);
        let dir = tempfile::tempdir().expect("tempdir");
        state.board.data_dir_override = Some(dir.path().to_path_buf());

        let mut b1 = Moodboard::new("b-crop-1", "Crop One", 1);
        b1.items = vec![
            item("img-1", 100.0, 200.0, 400.0, 200.0, 1),
            item("img-2", 560.0, 200.0, 200.0, 200.0, 2),
            BoardItem {
                id: "note-1".into(),
                item_id: BOARD_NOTE_ITEM_ID.into(),
                x: 100.0,
                y: 440.0,
                width: DEFAULT_NOTE_WIDTH,
                height: DEFAULT_NOTE_HEIGHT,
                z_index: 3,
                flip_h: false,
                grayscale: false,
                rotation_deg: 0.0,
                opacity: 1.0,
                note: Some("Sticky".into()),
                crop: None,
            },
        ];
        let b2 = Moodboard::new("b-crop-2", "Crop Two", 2);
        phoenix_core::board::save_boards(dir.path(), &[b1.clone(), b2.clone()])
            .expect("seed boards.json");
        state.board.boards = vec![b1, b2];
        state.open_board("b-crop-1");

        let key = |ch: &str| KeyEvent {
            key: Key::Text(ch.to_string()),
            mods: Mods::default(),
        };
        let enter_key = KeyEvent {
            key: Key::Enter,
            mods: Mods::default(),
        };

        // 1. Guards: empty selection, sticky note, multi-select, and Read-Only Mode are ignored.
        assert!(!handle_board_key(&mut state, &key("c")));
        assert!(state.board.crop_session.is_none());

        state.board.select_single("note-1".into());
        assert!(!handle_board_key(&mut state, &key("c")));
        assert!(state.board.crop_session.is_none());

        state.board.select_single("img-1".into());
        state.board.toggle_selected("img-2".into());
        assert!(!handle_board_key(&mut state, &key("c")));
        assert!(state.board.crop_session.is_none());

        state.board.select_single("img-1".into());
        state.prefs.read_only_mode = true;
        assert!(!handle_board_key(&mut state, &key("c")));
        assert!(state.board.crop_session.is_none());
        state.prefs.read_only_mode = false;

        // 2. Start crop via `C`, drag West & South handles, commit via `Enter`.
        assert!(handle_board_key(&mut state, &key("c")));
        assert!(state.board.crop_session.is_some());
        {
            let session = state.board.crop_session.as_mut().unwrap();
            let (_, _, fw, fh) = session.full_rect;
            session.working_crop = apply_crop_handle_drag(
                session.working_crop,
                CropHandle::W,
                100.0,
                0.0,
                fw,
                fh,
                session.flip_h,
                session.rotation_deg,
            );
            session.working_crop = apply_crop_handle_drag(
                session.working_crop,
                CropHandle::S,
                0.0,
                -50.0,
                fw,
                fh,
                session.flip_h,
                session.rotation_deg,
            );
        }
        assert!(handle_board_key(&mut state, &enter_key));
        assert!(state.board.crop_session.is_none());

        let cropped = state
            .active_board()
            .unwrap()
            .items
            .iter()
            .find(|i| i.id == "img-1")
            .unwrap()
            .clone();
        assert_eq!(
            cropped.crop,
            Some(CropRect {
                x: CROP_UNIT / 4,
                y: 0,
                w: (CROP_UNIT * 3) / 4,
                h: (CROP_UNIT * 3) / 4,
            })
        );
        // Card stays visually in place: x shifted +100, y unchanged, width 300, height 150.
        assert!((cropped.x - 200.0).abs() < 1e-2, "x={}", cropped.x);
        assert!((cropped.y - 200.0).abs() < 1e-2, "y={}", cropped.y);
        assert!((cropped.width - 300.0).abs() < 1e-2, "w={}", cropped.width);
        assert!(
            (cropped.height - 150.0).abs() < 1e-2,
            "h={}",
            cropped.height
        );
        assert!(state.board.dirty_board_ids.contains("b-crop-1"));

        // 3. Undo & Redo restore pre-crop and re-apply crop cleanly.
        assert!(state.undo_last_edit());
        let undone = state
            .active_board()
            .unwrap()
            .items
            .iter()
            .find(|i| i.id == "img-1")
            .unwrap()
            .clone();
        assert_eq!(undone.crop, None);
        assert!((undone.x - 100.0).abs() < 1e-2);
        assert!((undone.width - 400.0).abs() < 1e-2);
        assert!((undone.height - 200.0).abs() < 1e-2);

        assert!(state.redo_last_edit());
        let redone = state
            .active_board()
            .unwrap()
            .items
            .iter()
            .find(|i| i.id == "img-1")
            .unwrap()
            .clone();
        assert_eq!(redone.crop, cropped.crop);

        // 4. Re-enter crop, drag, cancel -> card untouched and selection retained!
        assert!(state.begin_board_crop());
        state.board.crop_session.as_mut().unwrap().working_crop = CropRect {
            x: 0,
            y: 0,
            w: CROP_UNIT / 2,
            h: CROP_UNIT / 2,
        };
        assert!(state.cancel_board_crop());
        assert!(state.board.crop_session.is_none());
        assert!(state.board.is_selected("img-1"));
        assert_eq!(
            state
                .active_board()
                .unwrap()
                .items
                .iter()
                .find(|i| i.id == "img-1")
                .unwrap()
                .crop,
            cropped.crop
        );

        // 5. Reset crop via reset_selected_board_item_crop restores uncropped bounds & records undo.
        state.prefs.read_only_mode = true;
        assert!(!state.reset_selected_board_item_crop());
        state.prefs.read_only_mode = false;
        assert!(state.reset_selected_board_item_crop());
        let reset = state
            .active_board()
            .unwrap()
            .items
            .iter()
            .find(|i| i.id == "img-1")
            .unwrap()
            .clone();
        assert_eq!(reset.crop, None);
        assert!((reset.x - 100.0).abs() < 1e-2);
        assert!((reset.y - 200.0).abs() < 1e-2);
        assert!((reset.width - 400.0).abs() < 1e-2);
        assert!((reset.height - 200.0).abs() < 1e-2);

        // Undo brings back the cropped state.
        assert!(state.undo_last_edit());
        assert_eq!(
            state
                .active_board()
                .unwrap()
                .items
                .iter()
                .find(|i| i.id == "img-1")
                .unwrap()
                .crop,
            cropped.crop
        );

        // 6. Full-frame commit normalizes crop to None.
        assert!(state.begin_board_crop());
        assert!(state.reset_active_crop_session_rect());
        assert!(state.commit_board_crop());
        assert_eq!(
            state
                .active_board()
                .unwrap()
                .items
                .iter()
                .find(|i| i.id == "img-1")
                .unwrap()
                .crop,
            None
        );

        // 7. Lifecycle cancellation: board switch, view switch, item delete, undo, app lock.
        state.board.select_single("img-1".into());
        assert!(state.begin_board_crop());
        state.open_board("b-crop-2");
        assert!(state.board.crop_session.is_none());

        state.open_board("b-crop-1");
        state.board.select_single("img-1".into());
        assert!(state.begin_board_crop());
        state.open_library_root();
        assert!(state.board.crop_session.is_none());

        state.open_board("b-crop-1");
        state.board.select_single("img-1".into());
        assert!(state.begin_board_crop());
        state.engage_lock_for_tests();
        assert!(state.board.crop_session.is_none());
        state.lock.locked = false;

        state.open_board("b-crop-1");
        state.board.select_single("img-1".into());
        assert!(state.begin_board_crop());
        assert!(state.undo_last_edit());
        assert!(state.board.crop_session.is_none());

        state.board.select_single("img-2".into());
        assert!(state.begin_board_crop());
        assert!(state.remove_selected_board_item());
        assert!(state.board.crop_session.is_none());

        // 8. Canvas render with active crop session paints crop handles & action pill cleanly.
        state.board.select_single("img-1".into());
        assert!(state.begin_board_crop());
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.state.board.crop_session.is_some());
    }

    #[test]
    fn crop_review_regressions_read_only_view_switches_reconcile_aspect_clamp_popovers_and_cursors()
    {
        use rune::{Env, Runtime};

        // 1. Uniform aspect-ratio clamping on narrow crops & Reset Crop (no distortion!).
        let mut sq_state = crate::demo_state(true, ActiveView::Board);
        let mut sq_board = Moodboard::new("b-aspect", "Aspect", 1);
        sq_board.items = vec![item("sq", 100.0, 100.0, 100.0, 100.0, 1)];
        sq_state.board.boards = vec![sq_board];
        sq_state.open_board("b-aspect");
        sq_state.board.select_single("sq".into());
        assert!(sq_state.begin_board_crop());
        // Crop to 10% width × 50% height (raw 10 × 50, aspect 1:5). Uniform clamp scales by 1.6x -> 16 × 80!
        let narrow_crop = CropRect::from_norm(0.25, 0.25, 0.10, 0.50);
        let (_, _, expected_nw, expected_nh) = narrow_crop.to_norm();
        let expected_aspect = expected_nw / expected_nh;
        sq_state.board.crop_session.as_mut().unwrap().working_crop = narrow_crop;
        assert!(sq_state.commit_board_crop());
        let cropped_sq = sq_state.active_board().unwrap().items[0].clone();
        assert!(cropped_sq.width >= MIN_ITEM_EXTENT && cropped_sq.height >= MIN_ITEM_EXTENT);
        assert!(
            ((cropped_sq.width / cropped_sq.height) - expected_aspect).abs() < 1e-3,
            "cropped aspect ratio must be preserved: {} / {} vs {}",
            cropped_sq.width,
            cropped_sq.height,
            expected_aspect
        );
        // Reset Crop restores a 1:1 square (NOT a stretched rectangle)!
        assert!(sq_state.reset_selected_board_item_crop());
        let reset_sq = sq_state.active_board().unwrap().items[0].clone();
        assert_eq!(reset_sq.crop, None);
        assert!(
            (reset_sq.width - reset_sq.height).abs() < 1e-2,
            "reset crop must preserve 1:1 square aspect ratio: {} × {}",
            reset_sq.width,
            reset_sq.height
        );

        // Max-extent uniform clamping also preserves aspect ratio (e.g. 2:1 -> 100_000 × 50_000).
        let (_, _, max_w, max_h) =
            cropped_world_rect((0.0, 0.0, 120_000.0, 60_000.0), None, false, 0.0);
        assert!((max_w - MAX_ITEM_EXTENT).abs() < 1e-2);
        assert!((max_h - MAX_ITEM_EXTENT * 0.5).abs() < 1e-2);

        // 2. Rotated crop handle cursors map through 45° increments cleanly.
        assert_eq!(CropHandle::N.cursor_for_rotation(0.0), Cursor::ResizeRow);
        assert_eq!(CropHandle::N.cursor_for_rotation(45.0), Cursor::ResizeNesw);
        assert_eq!(
            CropHandle::N.cursor_for_rotation(90.0),
            Cursor::ResizeColumn
        );
        assert_eq!(CropHandle::E.cursor_for_rotation(90.0), Cursor::ResizeRow);
        assert_eq!(CropHandle::Nw.cursor_for_rotation(90.0), Cursor::ResizeNesw);
        assert_eq!(CropHandle::Move.cursor_for_rotation(90.0), Cursor::Move);

        // 3. Enabling Read-Only Mode cancels active crop_session and active crop drag immediately.
        let mut state = crate::demo_state(true, ActiveView::Board);
        let first_id = state.store.id_at(0).expect("demo item 0");
        let second_id = state.store.id_at(1).expect("demo item 1");
        let mut board = Moodboard::new("b-reg", "Regressions", 1);
        let mut card_a = item("card-a", 40.0, 40.0, 200.0, 160.0, 1);
        card_a.item_id = first_id.0.to_string();
        let mut card_b = item("card-b", 320.0, 40.0, 200.0, 160.0, 2);
        card_b.item_id = second_id.0.to_string();
        board.items = vec![card_a.clone(), card_b.clone()];
        state.board.boards = vec![board];
        state.open_board("b-reg");
        state.board.select_single("card-a".into());
        assert!(state.begin_board_crop());
        state.board.drag = Some(BoardDrag::CropHandle {
            card_id: "card-a".into(),
            handle: CropHandle::E,
            start_crop: CropRect::FULL,
        });
        state.toggle_read_only_mode();
        assert!(state.prefs.read_only_mode);
        assert!(state.board.crop_session.is_none());
        assert!(state.board.drag.is_none());
        // Disable read-only mode again for remaining checks.
        state.toggle_read_only_mode();
        assert!(!state.prefs.read_only_mode);

        // 4. All view-switch & library-switch paths cancel crop_session.
        state.open_board("b-reg");
        state.board.select_single("card-a".into());
        assert!(state.begin_board_crop());
        crate::sidebar::open_all_items(&mut state);
        assert!(state.board.crop_session.is_none());
        assert_eq!(state.active_view, ActiveView::AllItems);

        state.open_board("b-reg");
        state.board.select_single("card-a".into());
        assert!(state.begin_board_crop());
        state.clear_all_filters();
        assert!(state.board.crop_session.is_none());
        assert_eq!(state.active_view, ActiveView::AllItems);

        state.open_board("b-reg");
        state.board.select_single("card-a".into());
        assert!(state.begin_board_crop());
        crate::command_palette::apply_palette_action(
            &mut state,
            crate::command_palette::PaletteAction::Item(first_id),
        );
        assert!(state.board.crop_session.is_none());
        assert_eq!(state.active_view, ActiveView::AllItems);

        state.open_board("b-reg");
        state.board.select_single("card-a".into());
        assert!(state.begin_board_crop());
        state.begin_library_switch(PathBuf::from("/tmp/suzaku-nonexistent-switch-test.db"));
        assert!(state.board.crop_session.is_none());
        state.library_preparing = None;

        // 5. `reconcile_saved_boards` cancels stale crop_session when remote moves/resizes card.
        state.open_board("b-reg");
        state.board.select_single("card-a".into());
        assert!(state.begin_board_crop());
        let mut drifted_board = state.active_board().unwrap().clone();
        drifted_board.items[0].x += 25.0;
        let meta_gen = state.board.meta_generation;
        state.reconcile_saved_boards(
            vec![drifted_board],
            Vec::new(),
            Vec::new(),
            HashMap::new(),
            meta_gen,
            Some("b-reg".into()),
        );
        assert!(
            state.board.crop_session.is_none(),
            "remote original_rect drift must cancel active crop_session immediately"
        );

        // Reset card-a back to (40, 40) for Rune interactive tests.
        state.active_board_mut().unwrap().items[0].x = 40.0;

        // 6. Right-clicking Card B while cropping Card A cancels Card A's crop, selects Card B,
        //    and picking "crop" starts cropping Card B; "open-viewer" cancels crop; toolbar
        //    popovers (Opacity / Align / Export) cancel crop cleanly.
        state.board.select_single("card-a".into());
        assert!(state.begin_board_crop());
        assert_eq!(
            state
                .board
                .crop_session
                .as_ref()
                .map(|s| s.card_id.as_str()),
            Some("card-a")
        );

        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                let theme = PhoenixTheme::from_state(s);
                board_canvas_view(s, &theme, cx)
            },
            (1200.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let (bx, by) = rt.find("board-item-card-b").expect("card-b mounted");
        rt.secondary_down(bx, by);
        rt.secondary_up(bx, by);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.board.crop_session.is_none(),
            "right-clicking Card B must cancel Card A's crop session"
        );
        assert!(rt.state.board.is_selected("card-b"));
        rt.resolve_popup(Some("crop")).expect("pick crop on card-b");
        rt.frame(2.0 / 60.0);
        assert_eq!(
            rt.state
                .board
                .crop_session
                .as_ref()
                .map(|s| s.card_id.as_str()),
            Some("card-b")
        );

        // Picking "open-viewer" from context menu cancels active crop session.
        let (bx2, by2) = rt.find("board-item-card-b").expect("card-b mounted");
        rt.secondary_down(bx2, by2);
        rt.secondary_up(bx2, by2);
        rt.frame(3.0 / 60.0);
        rt.resolve_popup(Some("open-viewer"))
            .expect("pick open-viewer on card-b");
        rt.frame(4.0 / 60.0);
        assert!(rt.state.board.crop_session.is_none());
        assert!(rt.state.viewer_open);
        rt.state.viewer_open = false;

        // Clicking Opacity, Align, and Export toolbar buttons while cropping cancels crop_session
        // so popovers open cleanly instead of hiding behind the crop pill.
        type PopoverCheck = (&'static str, fn(&DesktopState) -> bool);
        let popover_checks: [PopoverCheck; 3] = [
            ("board-tool-opacity", |s| s.board.opacity_menu_open),
            ("board-tool-arrange-menu", |s| s.board.arrange_menu_open),
            ("board-tool-export", |s| s.board.export_menu_open),
        ];
        for (i, (btn_key, check_open)) in popover_checks.into_iter().enumerate() {
            rt.state.board.close_popovers();
            rt.state.board.select_single("card-a".into());
            assert!(rt.state.begin_board_crop());
            rt.invalidate();
            rt.frame((5 + i * 2) as f64 / 60.0);
            let (tx, ty) = rt
                .find(btn_key)
                .unwrap_or_else(|| panic!("missing {btn_key}"));
            rt.pointer_down(tx, ty);
            rt.pointer_up(tx, ty);
            rt.frame((6 + i * 2) as f64 / 60.0);
            assert!(
                rt.state.board.crop_session.is_none(),
                "clicking {btn_key} must cancel active crop_session"
            );
            assert!(check_open(&rt.state), "{btn_key} popover should be open");
        }
    }
}
