//! PureRef-style Reference Moodboard / Infinite Canvas Mode.
//!
//! Renders an interactive, zoomable, pannable moodboard of library items persisted atomically
//! to `<data_dir>/boards.json` via [`phoenix_core::board`]. Board mutations never modify or
//! delete library items: removing an item from a board removes only the placement.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use phoenix_core::board::{
    BoardItem, MAX_BOARDS, MAX_COORD_ABS, MAX_ITEM_EXTENT, MAX_ITEMS_PER_BOARD, MAX_VIEWPORT_ZOOM,
    MIN_ITEM_EXTENT, MIN_VIEWPORT_ZOOM, Moodboard, load_boards, mutate_boards, upsert_board,
};
use phoenix_core::{FolderId, ItemEdit, ItemId, PhoenixError};
use rune::{
    Color, Cursor, Cx, Drag, El, Key, KeyEvent, MagnifyEvent, Phase, PointerButton, PointerPress,
    PopupItem, PopupMenu, SurfaceFit, Tx, WheelEvent, col, el, icon, row, text,
};

use crate::assets;
use crate::filter_ui::PIN_TOP;
use crate::state::{ActiveView, DesktopState};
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
        items: Vec<(String, f32, f32)>,
        before_snapshot: Vec<BoardItem>,
    },
    ResizeItem {
        item_id: String,
        corner: ResizeCorner,
        start_rect: (f32, f32, f32, f32),
        before_snapshot: Vec<BoardItem>,
    },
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

/// Desktop moodboard UI state owned by [`DesktopState`].
#[derive(Clone, Default)]
pub struct BoardUiState {
    pub boards: Vec<Moodboard>,
    pub active_board_id: Option<String>,
    pub selected_item_ids: HashSet<String>,
    pub selection_anchor_id: Option<String>,
    /// Floating Align / Normalize / Pack popover state on the board toolbar.
    pub arrange_menu_open: bool,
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
    /// Monotonic timestamp when a board was last dirtied (flushed after [`AUTOSAVE_DEBOUNCE_S`]).
    dirty_since_s: Option<f64>,
    /// Board IDs edited locally since the last flush (merged per-board on disk).
    dirty_board_ids: HashSet<String>,
    /// Items on disk before the first outstanding card edit, for immediate Undo.
    pending_item_bases: HashMap<String, Vec<BoardItem>>,
    /// Set when `boards.json` failed to load (e.g. corrupt or unsupported future schema) so
    /// Desktop never clobbers the unreadable file on exit or library switch.
    load_failed: bool,
    /// Test hook to override `<data_dir>` without attaching a live SQLite library.
    pub data_dir_override: Option<PathBuf>,
    /// Cached library metadata keyed by `BoardItem::item_id` (populated lazily for the active
    /// board when `ActiveView::Board` is open).
    item_meta_cache: HashMap<String, ResolvedBoardItem>,
    /// Lightweight per-board visible-item counts (`board.id -> count`) used by the sidebar when
    /// locked folders exist so closed boards display accurate public-item badges without hydrating
    /// `item_meta_cache` or probing disk.
    visible_count_cache: HashMap<String, usize>,
    /// Monotonic generation bumped whenever library/item/folder/lock mutations make cached
    /// moodboard metadata stale.
    meta_generation: u64,
    /// Generation at which `item_meta_cache` was last hydrated for `hydrated_board_id`.
    hydrated_generation: u64,
    /// Board ID whose items are currently hydrated in `item_meta_cache` (`None` = unhydrated).
    hydrated_board_id: Option<String>,
    /// Diagnostic count of batched SQLite hydration queries performed for moodboard metadata.
    #[cfg(test)]
    pub(crate) meta_query_count: u64,
    /// Diagnostic count of lightweight SQLite visible-count queries for sidebar board badges.
    #[cfg(test)]
    pub(crate) count_query_count: u64,
}

impl BoardUiState {
    /// Clears all selected moodboard placements and the selection anchor.
    pub fn clear_selection(&mut self) {
        self.selected_item_ids.clear();
        self.selection_anchor_id = None;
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

    /// Loads moodboards from `<data_dir>/boards.json` (silently empty if not created yet) and
    /// purges any stale item metadata from a previous library. Metadata is hydrated lazily when
    /// `ActiveView::Board` is active or opened.
    pub fn load_boards_from_library(&mut self) {
        self.purge_board_item_cache();
        self.board.dirty_since_s = None;
        self.board.dirty_board_ids.clear();
        self.board.pending_item_bases.clear();
        self.board.drag = None;
        self.board.clear_selection();
        self.board.arrange_menu_open = false;
        self.board.load_failed = false;
        let Some(dir) = self.boards_data_dir() else {
            return;
        };
        match load_boards(&dir) {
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

    /// Immediately clears all cached moodboard item metadata and visible counts from memory and
    /// bumps the invalidation generation without running any SQLite queries. Used on app lock,
    /// library switch, and lazy mutation invalidation so locked item metadata never lingers in
    /// memory.
    pub fn purge_board_item_cache(&mut self) {
        self.board.item_meta_cache.clear();
        self.board.visible_count_cache.clear();
        self.board.hydrated_board_id = None;
        self.board.meta_generation = self.board.meta_generation.wrapping_add(1);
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
            .flat_map(|b| b.items.iter().map(|i| i.item_id.clone()))
            .collect();
        if all_refs.is_empty() {
            for b in &self.board.boards {
                self.board.visible_count_cache.insert(b.id.clone(), 0);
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
                .filter(|it| visible_refs.contains(&it.item_id))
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
        self.board.hydrated_board_id = None;
        self.board.meta_generation = self.board.meta_generation.wrapping_add(1);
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
    /// `ActiveView::Board` is open, skipping SQLite completely when the active board is already
    /// fresh at the current `meta_generation`.
    pub fn ensure_active_board_cache(&mut self) {
        if self.active_view != ActiveView::Board {
            return;
        }
        let Some(active_id) = self.board.active_board_id.clone() else {
            return;
        };
        if self.board.hydrated_board_id.as_deref() == Some(active_id.as_str())
            && self.board.hydrated_generation == self.board.meta_generation
        {
            return;
        }
        // Evict any items belonging to previously viewed boards before hydrating the active one.
        self.board.item_meta_cache.clear();
        self.prime_board_cache(&active_id);
        self.board.hydrated_board_id = Some(active_id);
        self.board.hydrated_generation = self.board.meta_generation;
    }

    /// Returns `true` when `item` belongs to a folder currently locked in this desktop session.
    pub fn board_item_is_locked(&self, item: &BoardItem, locked_folders: &[FolderId]) -> bool {
        if locked_folders.is_empty() {
            return false;
        }
        if let Some(meta) = self.board.item_meta_cache.get(&item.item_id) {
            return meta.folders.iter().any(|f| locked_folders.contains(f));
        }
        if let Ok(num) = item.item_id.parse::<u32>()
            && let Some(summary) = self.store.get_by_id(ItemId(num))
        {
            return summary.folders.iter().any(|f| locked_folders.contains(f));
        }
        // Fail closed for unresolved items on a live library while locked folders exist.
        self.live_library.is_some()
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
                    for (id, start_x, start_y) in items {
                        if let Some(it) = board.items.iter_mut().find(|it| it.id == id) {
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
        }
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
        if self.prefs.read_only_mode || self.board.load_failed || self.is_locked() {
            return false;
        }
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
                let refs: Vec<_> = changed.iter().map(|it| it.item_id.clone()).collect();
                let visible = lib.visible_board_item_refs(&refs, &locked);
                refs.iter().any(|id| !visible.contains(id))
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
                current.updated_at_ms = now;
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
            self.prime_board_cache(board_id);
            self.board.hydrated_board_id = Some(board_id.to_string());
            self.board.hydrated_generation = self.board.meta_generation;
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
            self.board.dirty_board_ids.insert(id);
            self.board.dirty_since_s = Some(crate::tap_debounce::mono_s());
        }
    }

    /// Flushes ONLY locally dirtied moodboards via cross-process locked per-board upsert so
    /// unmodified sibling boards written by `phoenixd` are never clobbered. Does nothing when
    /// no board has been edited locally or when `boards.json` failed to load.
    pub fn flush_dirty_boards_save(&mut self) -> bool {
        if self.board.dirty_since_s.is_none() && self.board.dirty_board_ids.is_empty() {
            return true;
        }
        self.board.dirty_since_s = None;
        let dirty_ids: Vec<String> = self.board.dirty_board_ids.iter().cloned().collect();
        if self.prefs.read_only_mode || self.board.load_failed {
            return false;
        }
        let Some(dir) = self.boards_data_dir() else {
            self.board.dirty_board_ids.clear();
            return true;
        };
        // A failed or stale save must neither drop the dirty flag nor replace a newer
        // layout. Apply the whole pending set atomically, preserving concurrent renames.
        let result = mutate_boards(&dir, |boards| {
            for id in &dirty_ids {
                let Some(local) = self.board.boards.iter().find(|b| b.id == *id) else {
                    continue;
                };
                let current = boards
                    .iter_mut()
                    .find(|b| b.id == *id && b.created_at_ms == local.created_at_ms)
                    .ok_or_else(|| {
                        PhoenixError::InvalidInput("moodboard removed elsewhere".into())
                    })?;
                if let Some(base) = self.board.pending_item_bases.get(id) {
                    if current.items != *base {
                        return Err(PhoenixError::InvalidInput(
                            "moodboard changed elsewhere".into(),
                        ));
                    }
                    current.items.clone_from(&local.items);
                }
                current.viewport_x = local.viewport_x;
                current.viewport_y = local.viewport_y;
                current.viewport_zoom = local.viewport_zoom;
                current.updated_at_ms = local.updated_at_ms.max(current.updated_at_ms);
            }
            Ok(boards.clone())
        });
        match result {
            Ok(merged) => {
                self.board.boards = merged;
                self.board.dirty_board_ids.clear();
                self.board.pending_item_bases.clear();
                self.invalidate_board_item_cache();
            }
            Err(err) => {
                self.status_toast = Some(format!("Could not save moodboards: {err}"));
                return false;
            }
        }
        true
    }

    /// Flushes debounced moodboard edits from the frame poll hook.
    pub fn poll_board_autosave(&mut self) -> bool {
        if self.board.drag.is_some() {
            return false;
        }
        let Some(since) = self.board.dirty_since_s else {
            return false;
        };
        if crate::tap_debounce::mono_s() - since >= AUTOSAVE_DEBOUNCE_S {
            self.flush_dirty_boards_save();
            return true;
        }
        false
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
        self.board.clear_selection();
        self.board.arrange_menu_open = false;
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
                .map(|it| it.item_id.clone())
                .collect();
            Some(lib.visible_board_item_refs(&existing_refs, &locked))
        } else {
            None
        };
        let visible_existing: Vec<&BoardItem> = updated_board
            .items
            .iter()
            .filter(|it| match &closed_visible_refs {
                Some(vis) => vis.contains(&it.item_id),
                None => !self.board_item_is_locked(it, &locked),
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
                current.updated_at_ms = updated_board.updated_at_ms;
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
        self.refresh_board_visible_counts();
        if self.active_view == ActiveView::Board
            && self.board.active_board_id.as_deref() == Some(board_id)
        {
            self.prime_board_cache(board_id);
            self.board.hydrated_board_id = Some(board_id.to_string());
            self.board.hydrated_generation = self.board.meta_generation;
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
    fn apply_board_edit(&mut self, idx: usize, edit: BoardEdit<'_>) -> bool {
        let Some(dir) = self.boards_data_dir() else {
            match edit {
                BoardEdit::Rename(name) => {
                    self.board.boards[idx].name = name.into();
                    self.board.boards[idx].updated_at_ms = now_epoch_ms();
                }
                BoardEdit::Delete => {
                    self.board.boards.remove(idx);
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
                    boards[i].updated_at_ms = now_epoch_ms();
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
        if !self.apply_board_edit(idx, BoardEdit::Rename(&sanitized)) {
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
        if !self.apply_board_edit(idx, BoardEdit::Delete) {
            return false;
        }

        if self.board.active_board_id.as_deref() == Some(board_id) {
            self.board.clear_selection();
            self.board.arrange_menu_open = false;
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
        self.board.clear_selection();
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
            });
        }
        out
    }

    /// Primes metadata & folder memberships ONLY for items belonging to `board_id` in a single
    /// batched SQLite lookup so opening or refreshing a moodboard never queries items on closed
    /// boards.
    fn prime_board_cache(&mut self, board_id: &str) {
        let missing_refs: Vec<String> = self
            .board
            .boards
            .iter()
            .find(|b| b.id == board_id)
            .into_iter()
            .flat_map(|b| b.items.iter().map(|i| i.item_id.clone()))
            .filter(|r| !self.board.item_meta_cache.contains_key(r))
            .collect();
        self.hydrate_board_item_refs(missing_refs);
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

        if let Some(lib) = self.live_library.clone() {
            #[cfg(test)]
            {
                self.board.meta_query_count += 1;
            }
            let batch = lib.lookup_board_items_batch(&missing_refs);
            for (item_ref, found) in batch {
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
        }

        for item_ref in missing_refs {
            if self.board.item_meta_cache.contains_key(&item_ref) {
                continue;
            }
            if let Ok(num) = item_ref.parse::<u32>()
                && let Some(summary) = self.store.get_by_id(ItemId(num))
            {
                let path = self
                    .item_media_paths
                    .get(&summary.id)
                    .map(|(p, _)| p.clone());
                self.board.item_meta_cache.insert(
                    item_ref,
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
        Key::Text(s) if no_mod => match s.as_str() {
            "f" | "F" | "0" => {
                state.fit_active_board();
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
    let mut ordered_indices: Vec<usize> = board
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| !state.board_item_is_locked(item, &locked_folders))
        .map(|(idx, _)| idx)
        .collect();
    ordered_indices.sort_by(|&a, &b| {
        board.items[a]
            .z_index
            .cmp(&board.items[b].z_index)
            .then_with(|| a.cmp(&b))
    });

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
        });

    let (canvas_w, canvas_h) = state.board_viewport_size();
    let viewport =
        visible_world_viewport(vx, vy, zoom, canvas_w, canvas_h, VIEWPORT_CULL_MARGIN_PT);
    let show_handles = state.board.selected_count() == 1;

    if ordered_indices.is_empty() {
        canvas = canvas.child(empty_board_hint(board, theme));
    } else {
        for idx in ordered_indices {
            let item = &board.items[idx];
            let selected = state.board.is_selected(&item.id);
            let dragged = match &state.board.drag {
                Some(BoardDrag::MoveItems { items, .. }) => {
                    items.iter().any(|(id, _, _)| id == &item.id)
                }
                Some(BoardDrag::ResizeItem { item_id, .. }) => item_id == &item.id,
                _ => false,
            };
            if !selected && !dragged && !board_item_intersects_viewport(item, viewport) {
                continue;
            }
            canvas = canvas.child(render_board_item(
                state,
                item,
                vx,
                vy,
                zoom,
                selected,
                selected && show_handles,
                theme,
            ));
        }
    }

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

    if state.board.arrange_menu_open {
        canvas = canvas.child(arrange_popover(state, board, &locked_folders, theme));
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
            state.board.arrange_menu_open = false;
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
    item: &BoardItem,
    vx: f32,
    vy: f32,
    zoom: f32,
    selected: bool,
    show_handles: bool,
    theme: &PhoenixTheme,
) -> El {
    let (sx, sy) = world_to_screen(item.x, item.y, vx, vy, zoom);
    let sw = (item.width * zoom).max(8.0);
    let sh = (item.height * zoom).max(8.0);

    let meta = state.board.item_meta_cache.get(&item.item_id);
    // Decode capped tile-sized bitmaps (and optional Rec.709 grayscale conversion) off the UI
    // thread so multi-megapixel board items never stall pan/zoom/drag frames.
    let pixels = meta.and_then(|m| m.media_path.as_ref()).and_then(|path| {
        let edit = ItemEdit {
            flip_h: item.flip_h,
            ..ItemEdit::default()
        };
        assets::load_board_tile_async(path, edit, item.grayscale, state.waker.clone())
    });

    let item_id_for_drag = item.id.clone();
    let item_id_for_menu = item.id.clone();
    let local_id = meta.and_then(|m| m.local_id);

    let mut card = el()
        .key(format!("board-item-{}", item.id))
        .absolute(sx, sy)
        .w(sw)
        .h(sh)
        .rotate(item.rotation_deg.to_radians())
        .opacity(item.opacity.clamp(0.0, 1.0))
        .radius(4.0)
        .clip_rounded(4.0)
        .shadow(
            if selected { 10.0 } else { 4.0 },
            if selected { 26.0 } else { 14.0 },
            rgba(0, 0, 0, if selected { 0.55 } else { 0.36 }),
        )
        .border(
            if selected { 2.0 } else { 1.0 },
            if selected {
                theme.accent
            } else {
                rgba(255, 255, 255, 0.14)
            },
        )
        .cursor(if state.board.space_panning {
            Cursor::Grab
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
            match drag.phase {
                Phase::Down => {
                    s.board.arrange_menu_open = false;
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
                        let items: Vec<(String, f32, f32)> = board
                            .items
                            .iter()
                            .filter(|it| sel_set.contains(&it.id))
                            .map(|it| (it.id.clone(), it.x, it.y))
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
                        for (id, start_x, start_y) in items.iter() {
                            if let Some(it) = board.items.iter_mut().find(|it| it.id == *id) {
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
                                for (id, start_x, start_y) in items {
                                    if let Some(it) = board.items.iter_mut().find(|it| it.id == id)
                                    {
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
            if let Some(id) = local_id
                && s.store.get_by_id(id).is_some()
            {
                s.select_single(id);
                s.viewer_open = true;
            }
        })
        .on_secondary_press(
            move |s: &mut DesktopState, press: PointerPress, tx: &mut Tx| {
                s.board.arrange_menu_open = false;
                if !s.board.is_selected(&item_id_for_menu) {
                    s.board.select_single(item_id_for_menu.clone());
                } else {
                    s.board.selection_anchor_id = Some(item_id_for_menu.clone());
                }
                let selected_ids = s.unlocked_selected_board_item_ids();
                let sel_count = selected_ids.len();
                let sel_set: HashSet<String> = selected_ids.into_iter().collect();
                let (flip_on, gray_on) = s
                    .active_board()
                    .map(|b| {
                        let mut any = false;
                        let mut all_flip = true;
                        let mut all_gray = true;
                        for it in b.items.iter().filter(|it| sel_set.contains(&it.id)) {
                            any = true;
                            all_flip &= it.flip_h;
                            all_gray &= it.grayscale;
                        }
                        if any {
                            (all_flip, all_gray)
                        } else {
                            (false, false)
                        }
                    })
                    .unwrap_or((false, false));
                let remove_label = if sel_count > 1 {
                    format!("Remove {sel_count} Items from Board")
                } else {
                    "Remove from Board".to_string()
                };
                let mut menu = PopupMenu::new()
                    .item(PopupItem::new("flip", "Flip Horizontal").checked(flip_on))
                    .item(PopupItem::new("grayscale", "Grayscale").checked(gray_on))
                    .item(PopupItem::new("rotate-cw", "Rotate 90° CW"))
                    .item(PopupItem::new("rotate-ccw", "Rotate 90° CCW"))
                    .separator()
                    .item(PopupItem::new("front", "Bring to Front"))
                    .item(PopupItem::new("back", "Send to Back"));
                if local_id.is_some() {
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

    if let Some(px) = pixels {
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

    if let Some(note) = item.note.as_deref().filter(|n| !n.trim().is_empty()) {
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

    if show_handles {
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
                        let (nx, ny, nw, nh) = apply_corner_resize(
                            *start_rect,
                            *drag_corner,
                            drag.dx / z,
                            drag.dy / z,
                            true,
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
                s.board.arrange_menu_open = !s.board.arrange_menu_open;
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
                s.board.arrange_menu_open = false;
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
        ));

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
}
